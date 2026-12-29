//! One conversation driven from a window: it opens or starts a session, runs each turn in a worker thread, and
//! hands the agent's events back to the window's thread through a channel.
//!
//! The agent is moved into the worker for the turn and comes back when the turn ends, so the window never waits on
//! it. While a turn runs, a message is queued for the model (the runtime delivers it at the next step) and Stop
//! cancels the turn. Nothing here draws; src/gui shows a `Chat`.

mod ask;
pub(crate) mod connection;
mod desktop;
mod draft;
mod recovery;
mod suggestion;
pub use draft::{quote_path, Attachment, Draft, IMAGE_LIMIT};
pub use recovery::{Rewind, RewindRequest, RewindReview, UndoReview};

use crate::conversation::Conversation;
use crate::render::{self, ContextUse};
use crate::runtime::agent::{Agent, Shared, TurnError};
use crate::runtime::providers::RESPONSES;
use crate::session;
use crate::snapshots::{Checkpoint, Snapshots};
use crate::util;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

pub const EFFORTS: &[&str] = crate::modelmetadata::LEVELS;

/// Called from the worker thread when there is something new, e.g. to ask the window to repaint.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

enum Msg {
    Event(String, Value),
    Pictures(Vec<PathBuf>),
    Done(Box<Agent>, Result<(String, String), TurnError>, Draft, Notify),
}

/// Write keys of the agent's config to the session's config.json, so a resumed session keeps them.
pub fn save_config(agent: &Agent, dir: &Path, keys: &[&str]) {
    let path = dir.join("config.json");
    let mut data = util::read_json(&path).unwrap_or(json!({}));
    for k in keys {
        data[*k] = agent.cfg.get(*k).cloned().unwrap_or(Value::Null);
    }
    let _ = util::write_json_ascii(&path, &data);
}

/// Switch a session to another model. With a gateway the model's name picks the API; otherwise the session stays on
/// its own API. The default model of new sessions changes too when they use the same API.
pub fn switch_model(agent: &mut Agent, dir: &Path, model: &str) -> Result<(), String> {
    change_model(agent, dir, model, true)
}

pub(crate) fn change_model(agent: &mut Agent, dir: &Path, model: &str, save_default: bool) -> Result<(), String> {
    let _lock = agent.session_lock().map_err(|e| e.to_string())?;
    agent.sync();
    let (provider, settings) = model_settings(agent, model);
    if provider != agent.provider.name() {
        agent.switch_api(model, &provider, settings)?;
    } else {
        agent.cfg.insert("model".into(), json!(model));
        agent.cfg.extend(settings);
    }
    save_config(
        agent,
        dir,
        &[
            "model",
            "provider",
            "api_base",
            "context_window",
            "reasoning_effort",
            "api_key_env",
            "auth",
            "auth_source",
            "max_output_tokens",
            "request_extra",
            "service_tier",
        ],
    );
    if save_default {
        session::save_session_setting(&agent.cfg, "model", json!(model))?;
    }
    Ok(())
}

/// ACP uses the same protocol and model limits but never writes the connection's default model.
pub(crate) fn model_settings(agent: &Agent, model: &str) -> (String, Map<String, Value>) {
    let target = match agent.cfg.get("gateway").and_then(Value::as_object) {
        Some(gw) => session::gateway_route(model, gw),
        None => Map::new(),
    };
    let provider = target.get("provider").and_then(Value::as_str).unwrap_or(agent.provider.name()).to_string();
    let mut probe = agent.cfg.clone();
    probe.extend(target.clone());
    let mut settings = session::model_changes(&probe, model);
    settings.extend(target.into_iter().filter(|(k, _)| k != "provider"));
    (provider, settings)
}

fn validate_effort(cfg: &Map<String, Value>, level: &str) -> Result<(), String> {
    let efforts = session::model_efforts(cfg, None);
    if efforts.is_empty() {
        return Err("This model has no adjustable reasoning effort.".into());
    }
    if !efforts.contains(&level) {
        return Err(format!("Choose one of: {}.", efforts.join(", ")));
    }
    Ok(())
}

/// Persistent can spend much longer on a task. Opt this session in without changing the connection default.
pub fn set_effort(agent: &mut Agent, dir: &Path, level: &str) -> Result<(), String> {
    let _lock = agent.session_lock().map_err(|e| e.to_string())?;
    agent.sync();
    validate_effort(&agent.cfg, level)?;
    agent.cfg.insert("reasoning_effort".into(), json!(level));
    save_config(agent, dir, &["reasoning_effort"]);
    if level == crate::modelmetadata::PERSISTENT {
        return Ok(());
    }
    session::save_session_setting(&agent.cfg, "reasoning_effort", json!(level))
}

/// Change just one persisted setting, preserving provider defaults and unrelated edits in the file.
pub(crate) fn set_option(agent: &mut Agent, key: &str, value: Value) -> Result<(), String> {
    let _lock = agent.session_lock().map_err(|e| e.to_string())?;
    let path = agent.h.join("config.json");
    let mut cfg = util::read_json(&path).map_err(|e| e.to_string())?;
    let map = cfg.as_object_mut().ok_or("config.json must be a JSON object")?;
    map.insert(key.into(), value.clone());
    util::write_json_ascii(&path, &cfg).map_err(|e| e.to_string())?;
    agent.cfg.insert(key.into(), value.clone());
    if key == "progress_updates" {
        agent.load_prompt();
    }
    session::save_setting(key, value)
}

enum NextModel {
    Here(String),
    #[cfg(feature = "gui")]
    Other(connection::Target),
}

pub struct Chat {
    /// The session folder; None for a new conversation until its first message.
    pub dir: Option<PathBuf>,
    /// The folder the model works in.
    pub cwd: PathBuf,
    /// Started in a project folder (the sidebar groups it there).
    pub project: bool,
    pub conv: Conversation,
    /// The session's config as of the last turn: model, effort, provider.
    pub cfg: Map<String, Value>,
    /// "gpt-6.1-sol · high · context 1.0K/500.0K (0%) · …" after a turn.
    pub status: String,
    /// How full the model's context is, kept current while a turn runs.
    pub context: ContextUse,
    pub title: String,
    titling: crate::background::Titling,
    question: Option<suggestion::Question>,
    options: Map<String, Value>,
    next_model: Option<NextModel>,
    named: Option<Receiver<String>>,
    /// Messages queued while the model works, until the runtime delivers them.
    pub queued: Vec<String>,
    /// Put messages that a stop or error left unsent back in the composer.
    pub unsent: Vec<String>,
    /// Messages the model has not read yet, each with the service's ID for it, or "" in a turn of this process.
    pending: std::collections::VecDeque<(String, Draft)>,
    returned: Vec<Attachment>,
    /// When the running turn started (seconds since the epoch).
    pub started: Option<f64>,
    agent: Option<Agent>,
    shared: Option<Arc<Shared>>,
    rx: Option<Receiver<Msg>>,
    background: Option<desktop::Background>,
    /// Model and effort chosen before the session exists.
    overrides: Map<String, Value>,
    /// A desktop draft can choose a profile without activating it for other chats.
    draft_connection: Option<String>,
    /// The next message is the session's first: it carries the context block.
    fresh: bool,
    /// In no folder: the first message gives the session a workspace of its own.
    loose: bool,
    /// The questions of turns in this process, and the open ones of the background service.
    questions: ask::Asked,
    asks: Vec<Value>,
    /// What is typed for each request so far.
    answers: std::collections::HashMap<String, Vec<String>>,
}

impl Chat {
    /// A new conversation in *cwd*; the session is created by the first message.
    pub fn new_in(cwd: &Path, project: bool) -> Chat {
        Chat::new_with(cwd, project, Map::new())
    }

    /// A new conversation with settings of its own (model, effort, API), as `freehand --model …` gives them.
    pub fn new_with(cwd: &Path, project: bool, overrides: Map<String, Value>) -> Chat {
        Chat {
            dir: None,
            cwd: cwd.to_path_buf(),
            project,
            conv: Conversation::default(),
            cfg: session::new_config(cwd, true, &overrides),
            status: String::new(),
            context: ContextUse::default(),
            title: String::new(),
            question: None,
            options: Map::new(),
            next_model: None,
            titling: Default::default(),
            named: None,
            queued: vec![],
            unsent: vec![],
            pending: Default::default(),
            returned: vec![],
            started: None,
            agent: None,
            shared: None,
            rx: None,
            background: None,
            overrides,
            draft_connection: None,
            fresh: true,
            loose: false,
            questions: ask::asked(),
            asks: vec![],
            answers: Default::default(),
        }
    }

    /// A new conversation in no folder, as the Python window's "No project": its session works in
    /// $FREEHAND_HOME/workspaces/<id>, made with the session.
    pub fn new_loose(overrides: Map<String, Value>) -> Chat {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
        let mut chat = Chat::new_with(&home, false, overrides);
        chat.loose = true;
        chat
    }

    /// A conversation in no folder, not sent yet.
    pub fn is_loose(&self) -> bool {
        self.loose
    }

    /// An existing session, to read and to go on with.
    pub fn open(dir: &Path) -> Result<Chat, String> {
        let mut agent = Agent::new(dir).map_err(|e| e.to_string())?;
        agent.log_to_stderr = false;
        agent.steerable = true;
        agent.login_hint = "Settings › Sign in".into();
        let working = util::FileLock::held(&dir.join(".state/session.lock"));
        agent.start_with_repair(!working)?;
        let info = session::info(dir);
        let cwd = info.as_ref().and_then(|i| i.cwd()).map(PathBuf::from).unwrap_or_else(|| dir.to_path_buf());
        crate::hooks::attach(&mut agent, &cwd);
        let project = info.as_ref().map(|i| i.project().is_some()).unwrap_or(false);
        let title = info.map(|i| i.title).unwrap_or_default();
        let fresh = agent.items.is_empty();
        let status = if fresh { String::new() } else { render::status_text(&agent) };
        Ok(Chat {
            dir: Some(dir.to_path_buf()),
            cwd,
            project,
            conv: Conversation::history(dir, working),
            cfg: agent.cfg.clone(),
            status,
            context: ContextUse::of_agent(&agent),
            title,
            question: suggestion::Question::load(dir),
            options: Map::new(),
            next_model: None,
            titling: Default::default(),
            named: None,
            queued: vec![],
            unsent: vec![],
            pending: Default::default(),
            returned: vec![],
            started: None,
            shared: Some(agent.shared.clone()),
            agent: Some(agent),
            rx: None,
            background: None,
            overrides: Map::new(),
            draft_connection: None,
            fresh,
            loose: false,
            questions: ask::asked(),
            asks: vec![],
            answers: Default::default(),
        })
    }

    pub fn busy(&self) -> bool {
        self.rx.is_some() || self.background.is_some()
    }

    pub fn model(&self) -> String {
        self.cfg.get("model").and_then(Value::as_str).unwrap_or("").to_string()
    }

    pub fn effort(&self) -> String {
        self.cfg.get("reasoning_effort").and_then(Value::as_str).unwrap_or("").to_string()
    }

    /// A new default can follow an unsent draft, but a started conversation owns its connection.
    #[cfg(feature = "gui")]
    pub(crate) fn refresh_default(&mut self) {
        if self.dir.is_none() && self.draft_connection.is_none() && !self.overrides.contains_key("provider") {
            self.cfg = session::new_config(&self.cwd, true, &self.overrides);
        }
    }

    pub fn provider(&self) -> String {
        self.cfg.get("provider").and_then(Value::as_str).unwrap_or(RESPONSES).to_string()
    }

    /// Another window may have advanced or rewound this session since the last turn.
    pub fn refresh(&mut self) -> bool {
        let Some(agent) = self.agent.as_mut() else { return false };
        if !agent.sync() {
            return false;
        }
        self.fresh = agent.items.is_empty();
        self.conv = Conversation::load(&agent.h);
        self.status = if self.fresh { String::new() } else { render::status_text(agent) };
        self.context = ContextUse::of_agent(agent);
        if let Some(info) = session::info(&agent.h) {
            self.title = info.title;
        }
        self.reload_question();
        true
    }

    /// Why a call would fail now (no sign-in, no key), for a banner.
    pub fn credentials_problem(&self) -> Option<String> {
        session::credentials_problem(&self.cfg)
    }

    /// Send a message: start a turn, or queue the message while one runs.
    pub fn send(&mut self, text: &str, notify: Notify) -> Result<(), String> {
        self.send_draft(&Draft::plain(text), notify)
    }

    fn give_back(&mut self, draft: Draft) {
        if !draft.text.is_empty() {
            self.unsent.push(draft.text);
        }
        self.returned.extend(draft.files);
    }

    pub fn restore(&mut self, draft: &mut Draft) {
        if !self.unsent.is_empty() {
            if !draft.text.is_empty() {
                self.unsent.push(std::mem::take(&mut draft.text));
            }
            draft.text = std::mem::take(&mut self.unsent).join("\n\n");
        }
        if !self.returned.is_empty() {
            self.returned.append(&mut draft.files);
            draft.files = std::mem::take(&mut self.returned);
        }
    }

    #[cfg(feature = "gui")]
    pub(crate) fn change_project(&mut self, dir: Option<&Path>) {
        self.loose = dir.is_none();
        self.project = dir.is_some();
        self.cwd = dir.map(Path::to_path_buf).unwrap_or_else(util::home_dir);
        self.cfg.insert("workdir".into(), json!(self.cwd.to_string_lossy()));
    }

    #[cfg(feature = "gui")]
    pub(crate) fn choose_connection(&mut self, id: &str, model: &str) -> Result<(), String> {
        if self.dir.is_some() || self.busy() {
            return Err("Choose another connection in a new chat.".into());
        }
        let mut settings = session::read_settings()?;
        if !settings.get("connections").is_some_and(|c| c[id]["config"].is_object()) {
            return Err("Connection no longer available. Refresh the list.".into());
        }
        session::activate(&mut settings, id);
        let mut overrides = self.overrides.clone();
        for k in session::connection_settings() {
            overrides.remove(k);
        }
        if !model.is_empty() {
            overrides.insert("model".into(), json!(model));
        }
        self.cfg = session::config_from_settings(&self.cwd, true, &overrides, &settings);
        self.overrides = overrides;
        self.draft_connection = Some(id.into());
        Ok(())
    }

    fn draft_settings(&self) -> Result<Map<String, Value>, String> {
        let mut settings = session::read_settings()?;
        if let Some(id) = &self.draft_connection {
            if session::profile_id(&self.cfg, &settings) != Some(id.as_str()) {
                return Err("This connection changed. Pick the connection again before sending.".into());
            }
            session::activate(&mut settings, id);
        }
        Ok(settings)
    }

    fn ensure_session(&mut self) -> Result<(), String> {
        if self.dir.is_none() {
            let cwd = (!self.loose).then_some(self.cwd.as_path());
            let settings = self.draft_settings()?;
            let d = session::create_with_settings(cwd, true, &self.overrides, self.project, true, None, &settings)
                .map_err(|e| e.to_string())?;
            let opened = Chat::open(&d)?;
            let conv = std::mem::take(&mut self.conv);
            *self = opened;
            self.conv = conv;
        }
        Ok(())
    }

    pub fn send_draft(&mut self, draft: &Draft, notify: Notify) -> Result<(), String> {
        if self.background.is_some() {
            return self.send_desktop(draft, notify, true);
        }
        if draft.is_empty() {
            return Ok(());
        }
        let (asked, parts) = draft.parts()?;
        if self.busy() {
            let shared = self.shared.as_ref().ok_or("the session is not open")?;
            shared.queue_message(&asked, parts);
            self.queued.push(draft.label());
            self.pending.push_back((String::new(), draft.clone()));
            return Ok(());
        }
        self.ensure_session()?;
        let dir = self.dir.clone().unwrap();
        self.refresh();
        self.question = None;
        let mut agent = self.agent.take().ok_or("the session is not open")?;
        let fresh = self.fresh;
        let snapshots = Snapshots::new(
            &dir,
            agent
                .cfg
                .get("workdir")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(Path::new)
                .unwrap_or(&self.cwd),
        );
        if self.title.is_empty() {
            self.title = session::clip_title(util::splitlines(&asked).next().unwrap_or(""), 80);
        }
        self.conv.sent(&asked, false);
        let t0 = util::now();
        self.started = Some(t0);
        let work = self.cwd.clone();
        let (tx, rx) = mpsc::channel();
        let events = tx.clone();
        let wake = notify.clone();
        agent.observer = Some(Box::new(move |kind, data| {
            let event = if kind == "delivered" {
                let paths = crate::control::store_queued(&dir, data);
                json!({"text":data["text"],"pictures":paths})
            } else {
                data.clone()
            };
            let _ = events.send(Msg::Event(kind.to_string(), event));
            wake();
        }));
        self.ask_with(&mut agent, &notify);
        let questions = self.questions.clone();
        agent.reset_cancel();
        self.shared = Some(agent.shared.clone());
        self.rx = Some(rx);
        let draft = draft.clone();
        std::thread::spawn(move || {
            let body: std::borrow::Cow<'_, str> = if fresh {
                let trusted = agent.cfg.get("project_instructions") != Some(&json!(false));
                std::borrow::Cow::Owned(session::context_block(&work, 40000, trusted) + &asked)
            } else {
                std::borrow::Cow::Borrowed(&asked)
            };
            let result = agent.submit_recorded(
                &*body,
                parts,
                false,
                Agent::interrupted_with_reply,
                |a| {
                    let mut paths = Vec::new();
                    for image in draft.images() {
                        match crate::inputs::store_image(&a.h, image) {
                            Ok(path) => paths.push(path),
                            Err(e) => {
                                for p in paths {
                                    let _ = std::fs::remove_file(p);
                                }
                                return Err(e.into());
                            }
                        }
                    }
                    if !paths.is_empty() {
                        let _ = tx.send(Msg::Pictures(paths));
                    }
                    Checkpoint::begin(a, snapshots, &asked)
                },
                |checkpoint, agent, result| {
                    let _ = checkpoint.record(agent, |_| {});
                    crate::control::record_outcome(&agent.h, result);
                },
            );
            questions.finish_turn(result.as_ref().is_ok_and(|(s, _)| matches!(s.as_str(), "replied" | "done")));
            if matches!(result, Err(TurnError::Cancelled)) {
                questions.clear();
            }
            if let Ok((status, _)) = &result {
                crate::hooks::post_turn(&agent.h, &work, status, util::now() - t0)
            }
            agent.observer = None;
            let _ = tx.send(Msg::Done(Box::new(agent), result, draft, notify.clone()));
            notify();
        });
        Ok(())
    }

    /// Stop the running turn; the command it runs is killed.
    pub fn stop(&self) {
        let _ = self.try_stop();
    }

    pub(crate) fn try_stop(&self) -> Result<(), String> {
        if let Some(bg) = &self.background {
            bg.client.post("interrupt", json!({}))?;
        } else if let (true, Some(shared)) = (self.busy(), &self.shared) {
            shared.cancel();
        }
        Ok(())
    }

    /// Take what the worker reported. True when something changed.
    pub fn poll(&mut self) -> bool {
        self.sync_answers();
        let changed = self.poll_turn();
        if !self.busy() {
            if let Some(next) = self.next_model.take() {
                if let Err(text) = self.select_model(next) {
                    self.conv.entries.push(crate::conversation::Entry::Note { text, error: true });
                }
                return true;
            }
        }
        changed
    }

    fn poll_turn(&mut self) -> bool {
        if self.background.is_some() {
            return self.poll_background();
        }
        let mut changed = false;
        if let Some(names) = &self.named {
            match names.try_recv() {
                Ok(title) => {
                    self.title = self.dir.as_deref().and_then(session::info).map(|i| i.title).unwrap_or(title);
                    self.named = None;
                    changed = true;
                }
                Err(TryRecvError::Disconnected) => self.named = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        loop {
            let Some(rx) = &self.rx else { return changed };
            let msg = match rx.try_recv() {
                Ok(m) => m,
                Err(TryRecvError::Empty) => return changed,
                Err(TryRecvError::Disconnected) => {
                    self.rx = None;
                    self.conv.finished("error", "the turn stopped unexpectedly", util::now());
                    return true;
                }
            };
            changed = true;
            match msg {
                Msg::Pictures(paths) => {
                    self.conv.pictures.insert(self.conv.entries.len() - 1, paths);
                }
                Msg::Event(kind, data) => {
                    if kind == "delivered" && self.pending.pop_front().is_some() {
                        self.queued.remove(0);
                        if let Some(pics) = data["pictures"].as_array().filter(|v| !v.is_empty()) {
                            let paths = pics.iter().filter_map(Value::as_str).map(PathBuf::from).collect();
                            self.conv.pictures.insert(self.conv.entries.len(), paths);
                        }
                    }
                    self.context.observe(&self.cfg, &kind, &data);
                    self.conv.apply(&kind, &data, util::now());
                }
                Msg::Done(agent, result, asked, notify) => {
                    let reply = match &result {
                        Ok((status, text)) if matches!(status.as_str(), "replied" | "done") => Some(text),
                        _ => None,
                    }
                    .filter(|_| !agent.shared.is_cancelled());
                    let replied = reply.is_some();
                    self.fresh = agent.items.is_empty();
                    if let Some(reply) = reply.filter(|_| self.named.is_none()) {
                        let (tx, rx) = mpsc::channel();
                        let wake = notify.clone();
                        self.titling.start(&agent.h, &asked.text, reply, move |name| {
                            let _ = tx.send(name);
                            wake();
                        });
                        self.named = Some(rx);
                    }
                    if !agent.submitted {
                        // A lock error or an early stop precedes the first journal entry. Remove only the
                        // optimistic bubble, leaving any previous messages and the draft in the window.
                        if matches!(self.conv.entries.last(), Some(crate::conversation::Entry::User { .. })) {
                            self.conv.entries.pop();
                            self.conv.pictures.remove(&self.conv.entries.len());
                        }
                        if self.fresh {
                            self.title = session::info(&agent.h).map(|i| i.title).unwrap_or_default();
                        }
                        self.give_back(asked);
                    }
                    self.rx = None;
                    self.started = None;
                    let now = util::now();
                    match result {
                        Ok((status, summary)) => self.conv.finished(&status, &summary, now),
                        Err(TurnError::Cancelled) => {
                            self.conv.finished("interrupted", "Interrupted · tell the model what to do instead", now)
                        }
                        Err(e) => self.conv.finished("error", &e.to_string(), now),
                    }
                    // The last call can already have started when more messages arrive.
                    agent.shared.take_pending();
                    let pending = std::mem::take(&mut self.pending);
                    self.queued.clear();
                    self.cfg = agent.cfg.clone();
                    self.status = render::status_text(&agent);
                    self.context = ContextUse::of_agent(&agent);
                    self.agent = Some(*agent);
                    for (key, value) in std::mem::take(&mut self.options) {
                        if let Err(e) = self.set_communication(&key, value == true, true) {
                            self.conv.entries.push(crate::conversation::Entry::Note { text: e, error: true });
                        }
                    }
                    if replied {
                        self.reload_question();
                    }
                    for (_, draft) in pending {
                        if !replied || self.send_draft(&draft, notify.clone()).is_err() {
                            self.give_back(draft);
                        }
                    }
                }
            }
        }
    }

    pub fn pending_communication(&self, key: &str) -> Option<bool> {
        self.options.get(key).and_then(Value::as_bool)
    }

    /// The current-conversation scope also sets the default for new sessions, as in the browser.
    pub fn set_communication(&mut self, key: &str, on: bool, current: bool) -> Result<(), String> {
        if !matches!(key, "progress_updates" | "next_question") {
            return Err(format!("{key} cannot be set here."));
        }
        if !current || self.dir.is_none() {
            session::save_setting(key, json!(on))?;
            if self.dir.is_none() {
                self.cfg.insert(key.into(), json!(on));
                self.overrides.insert(key.into(), json!(on));
            }
            return Ok(());
        }
        if let Some(bg) = &self.background {
            bg.client.post("config", json!({"key":key,"value":on}))?;
        }
        let Some(agent) = self.agent.as_mut() else {
            self.options.insert(key.into(), json!(on));
            return Ok(());
        };
        let result = set_option(agent, key, json!(on));
        self.cfg = agent.cfg.clone();
        if key == "next_question" {
            self.question = None;
            if self.cfg.get(key) == Some(&Value::Bool(true)) {
                self.reload_question();
            }
        }
        result
    }

    pub fn pending_model(&self) -> Option<&str> {
        match self.next_model.as_ref()? {
            NextModel::Here(model) => Some(model),
            #[cfg(feature = "gui")]
            NextModel::Other(target) => Some(&target.model),
        }
    }

    #[cfg(feature = "gui")]
    pub(crate) fn switch_connection(&mut self, target: connection::Target) -> Result<(), String> {
        self.select_model(NextModel::Other(target))
    }

    pub fn set_model(&mut self, model: &str) -> Result<(), String> {
        if self.dir.is_none() {
            let settings = self.draft_settings()?;
            self.overrides.insert("model".into(), json!(model));
            self.cfg = session::config_from_settings(&self.cwd, true, &self.overrides, &settings);
            return Ok(());
        }
        self.select_model(NextModel::Here(model.into()))
    }

    fn select_model(&mut self, next: NextModel) -> Result<(), String> {
        // The service owns its pending choice even if the window closes before this turn finishes.
        if let Some(bg) = &self.background {
            let request = match &next {
                NextModel::Here(model) => json!({"key":"model","value":model}),
                #[cfg(feature = "gui")]
                NextModel::Other(target) => json!({"key":"connection_model","value":{
                    "id":target.id,"model":target.model,"scope":target.scope}}),
            };
            bg.client.post("config", request)?;
        }
        if self.busy() {
            self.next_model = match next {
                NextModel::Here(ref model) if *model == self.model() => None,
                change => Some(change),
            };
            return Ok(());
        }
        let agent = self.agent.as_mut().ok_or("Reopen this chat to change models.")?;
        match next {
            NextModel::Here(model) => change_model(agent, self.dir.as_deref().unwrap(), &model, false)?,
            #[cfg(feature = "gui")]
            NextModel::Other(target) => target.apply(agent)?,
        }
        self.question = None;
        self.status = render::status_text(agent);
        self.context = ContextUse::of_agent(agent);
        self.cfg = agent.cfg.clone();
        Ok(())
    }

    pub fn set_effort(&mut self, level: &str) -> Result<(), String> {
        validate_effort(&self.cfg, level)?;
        match (self.agent.as_mut(), &self.dir) {
            (Some(agent), Some(dir)) => {
                self.question = None;
                set_effort(agent, dir, level)?;
                self.cfg = agent.cfg.clone();
            }
            (None, Some(_)) => return Err("Wait until the model has finished, or stop it.".into()),
            (_, None) => {
                let settings = self.draft_settings()?;
                self.overrides.insert("reasoning_effort".into(), json!(level));
                self.cfg = session::config_from_settings(&self.cwd, true, &self.overrides, &settings);
            }
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "gui"))]
mod catalog_tests {
    use super::*;
    use crate::runtime::{auth::oauth::OAuth, providers};

    #[test]
    fn catalog_draft_pins_the_route_until_session_creation_and_rejects_a_changed_host() {
        let Some(home) = crate::common::isolated(|_| {}) else { return };
        let extra = session::service_settings("abliteration", &[], None).unwrap();
        session::set_default_provider(providers::CHAT, &extra).unwrap();
        let abl = session::load_settings()["active_connection"].as_str().unwrap().to_owned();
        session::default_oauth(OAuth::OpenCode).unwrap();
        let mut draft = Chat::new_in(&home, true);
        draft.choose_connection(&abl, "abliterated-model-large-v2").unwrap();
        draft.set_effort("high").unwrap();
        draft.ensure_session().unwrap();
        assert_eq!(draft.cfg["connection_id"], abl);
        assert_eq!(draft.cfg["model"], "abliterated-model-large-v2");
        assert_eq!(draft.cfg["api_key_env"], "ABLITERATION_API_KEY");
        assert_eq!(draft.cfg["auth"], "api_key");
        assert_eq!(session::load_settings()["auth"], "opencode");
        assert!(draft.choose_connection(&abl, "").is_err());
        let mut other = Chat::new_loose(Default::default());
        other.choose_connection(&abl, "").unwrap();
        let mut settings = session::load_settings();
        settings["connections"][&abl]["config"]["api_base"] = json!("https://changed.example/v1");
        session::write_settings(&settings).unwrap();
        assert!(other.ensure_session().is_err());
        assert!(other.dir.is_none());
    }
}
