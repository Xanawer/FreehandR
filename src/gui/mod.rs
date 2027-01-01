//! `freehand app`: the desktop window, drawn with egui as the Python Freehand's window is drawn with HTML
//! (src/freehand/web): the sidebar with the projects and their conversations, the conversation, and the composer.
//! No browser and no web page: the window runs the same agent runtime as the command line, on the same session
//! files and the same settings (config.json's `web_theme`, `show_thinking` and `web_projects`).

mod activity;
mod communication;
mod context;
mod copilot;
mod details;
mod find;
mod icons;
#[cfg(test)]
mod interaction_tests;
mod jobs;
mod math;
mod md;
mod media;
mod model_preferences;
mod repo_scan;
mod rewind;
use crate::modelicons as models;
use crate::projects as store;
mod theme;
mod tuning_stats;
mod view;

use crate::chat::{Chat, Draft, Notify};
use crate::runtime::{auth, tuning};
use crate::services::keyed_services;
use crate::session::{self, Info};
use crate::util;
use eframe::egui;
use egui::{
    Align, Color32, CornerRadius, Frame, Id, Key, Margin, Modifiers, Rect, RichText, ScrollArea, Sense, Stroke, Ui,
};
use jobs::Job;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use theme::Palette;
use view::{Action, MdCache, ModelList};

/// The sidebar's width (`#app { grid-template-columns: 264px … }`).
const SIDEBAR: f32 = 264.0;
const SESSION_MENU_WIDTH: f32 = 248.0;
/// On macOS the window has no title bar: its buttons sit over the sidebar, as in the Python desktop app.
const MAC: bool = cfg!(target_os = "macos");

fn viewport() -> egui::ViewportBuilder {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("FreehandR")
        .with_inner_size([1280.0, 820.0])
        .with_min_inner_size([760.0, 480.0]);
    if MAC {
        // None makes eframe replace the bundle's Dock icon with its own when the window opens.
        viewport = viewport
            .with_icon(egui::IconData::default())
            .with_fullsize_content_view(true)
            .with_titlebar_shown(false)
            .with_title_shown(false);
    }
    viewport
}

/// Open the window in *start*, or on *session* when one is given.
pub fn run(start: Option<PathBuf>, session: Option<PathBuf>) -> i32 {
    crate::session::sync_catalog_later();
    let options = eframe::NativeOptions { viewport: viewport(), ..Default::default() };
    match eframe::run_native("FreehandR", options, Box::new(move |cc| Ok(Box::new(App::new(cc, start, session))))) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("The window could not open: {e}");
            1
        }
    }
}

/// An open conversation and what the person is typing in it.
struct Open {
    chat: Chat,
    draft: Draft,
    imports: media::Imports,
    was_busy: bool,
    last_title: String,
}

impl Open {
    fn new(chat: Chat) -> Self {
        let last_title = chat.title.clone();
        Self { chat, draft: Draft::default(), was_busy: false, imports: Default::default(), last_title }
    }

    fn has_draft(&self) -> bool {
        self.imports.busy() || !self.draft.is_empty()
    }
}

enum Dialog {
    Activity,
    Search(find::Search),
    Repos(repo_scan::Picker),
    Rewind(Box<rewind::Review>),
    Settings,
    Rename { dir: PathBuf, text: String },
    Trust { cwd: PathBuf, key: String, shown: String },
    Switch { dir: PathBuf, target: crate::chat::connection::Target },
    Delete { dir: PathBuf, title: String },
}

struct Toast {
    text: String,
    error: bool,
    until: f64,
}

struct SidebarKey {
    sessions_rev: u64,
    sessions_len: usize,
    added_len: usize,
    hidden_len: usize,
    working_first: bool,
    query: String,
    shown_cwd: Option<PathBuf>,
    busy: Vec<PathBuf>,
}

struct SidebarCache {
    key: SidebarKey,
    groups: Vec<store::Project>,
    working: Vec<(String, store::Row)>,
}

struct SettingsSnapshot {
    rtk_detail: String,
    pxpipe_detail: String,
    chatgpt_detail: String,
    copilot_ready: bool,
    copilot_detail: String,
}

struct App {
    settings: store::Settings,
    preferences: communication::Preferences,
    tuning: tuning::Tuning,
    tuning_stats: tuning_stats::Panel,
    sessions: Vec<Info>,
    sessions_rev: u64,
    seen_db_stamp: (Option<util::FileStamp>, Option<util::FileStamp>),
    bg_refresh: Option<std::sync::mpsc::Receiver<Vec<Info>>>,
    sidebar_cache: Option<SidebarCache>,
    settings_cache: Option<SettingsSnapshot>,
    was_focused: bool,
    refreshed: f64,
    open: Vec<Open>,
    current: usize,
    /// The sidebar's search, while it is open.
    search: Option<String>,
    md: MdCache,
    models: HashMap<String, ModelList>,
    model_preferences: model_preferences::ModelPreferences,
    model_jobs: HashMap<String, std::sync::mpsc::Receiver<Result<Vec<String>, String>>>,
    dialog: Option<Dialog>,
    toast: Option<Toast>,
    status: Option<Job>,
    /// Signed in with ChatGPT, as the last `freehand status` found it.
    signed_in: bool,
    oauth: [bool; auth::oauth::OAuth::ALL.len()],
    login: Option<(Job, &'static str)>,
    device: Option<copilot::DeviceLogin>,
    consent: bool,
    /// The service whose key is being typed, an index into keyed_services().
    key_open: Option<usize>,
    /// The environment variables a key is saved under in auth.json, as the last `freehand status` found them.
    saved_keys: HashSet<String>,
    key_text: String,
    key_default: bool,
    notify: Notify,
    sidebar: bool,
    inbox: activity::Inbox,
    drawer: details::Drawer,
    /// Projects showing all their conversations, not only the first MAX_LISTED.
    unfolded: HashSet<String>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, start: Option<PathBuf>, session: Option<PathBuf>) -> App {
        egui_extras::install_image_loaders(&cc.egui_ctx);
        theme::install_fonts(&cc.egui_ctx);
        let settings = store::Settings::load();
        theme::apply(&cc.egui_ctx, &settings.theme);
        let ctx = cc.egui_ctx.clone();
        let notify: Notify = Arc::new(move || ctx.request_repaint());
        let sessions = session::all_sessions();
        let first = start.filter(|d| usable_start(d)).or_else(|| {
            store::projects(&sessions, &settings.projects, None).into_iter().find_map(|p| p.path.filter(|p| p.is_dir()))
        });
        let chat = match &first {
            Some(dir) => Chat::new_in(dir, true),
            None => Chat::new_loose(Default::default()),
        };
        let mut app = App {
            settings,
            preferences: Default::default(),
            tuning: Default::default(),
            tuning_stats: Default::default(),
            sessions,
            sessions_rev: 0,
            seen_db_stamp: (None, None),
            bg_refresh: None,
            sidebar_cache: None,
            settings_cache: None,
            was_focused: true,
            refreshed: util::now(),
            open: vec![Open::new(chat)],
            current: 0,
            search: None,
            md: MdCache::new(),
            models: HashMap::new(),
            model_preferences: model_preferences::ModelPreferences::load(),
            model_jobs: HashMap::new(),
            dialog: None,
            toast: None,
            status: None,
            signed_in: auth::Store::default().has_login(),
            oauth: auth::oauth::OAuth::ALL.map(|p| auth::Store::default().has_oauth(p)),
            login: None,
            device: None,
            consent: false,
            key_open: None,
            saved_keys: auth::Store::default().api_keys().keys().cloned().collect(),
            key_text: String::new(),
            key_default: true,
            inbox: activity::Inbox::new(notify.clone()),
            drawer: Default::default(),
            notify,
            sidebar: true,
            unfolded: HashSet::new(),
        };
        if let Some(dir) = session {
            app.show_session(&dir);
        }
        app.refresh_inbox();
        app
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some(Toast { text: text.into(), error, until: util::now() + if error { 8.0 } else { 4.0 } });
    }

    fn apply_sessions(&mut self, sessions: Vec<Info>) {
        let changed = self.sessions.len() != sessions.len()
            || self.sessions.iter().zip(&sessions).any(|(a, b)| {
                a.path != b.path
                    || a.title != b.title
                    || a.turns != b.turns
                    || a.asked != b.asked
                    || a.updated != b.updated
                    || a.has_messages != b.has_messages
                    || a.data.get("pinned") != b.data.get("pinned")
                    || a.data.get("archived") != b.data.get("archived")
            });
        self.sessions = sessions;
        if changed {
            self.sessions_rev = self.sessions_rev.wrapping_add(1);
        }
        // Background titles can arrive after the service has announced the end of the turn.
        if let Some(dir) = &self.chat().dir {
            if let Some(info) = self.sessions.iter().find(|i| i.path == *dir && !i.title.is_empty()) {
                self.open[self.current].chat.title.clone_from(&info.title);
            }
        }
        self.refreshed = util::now();
        let db_home = auth::home();
        let db_stamp = (
            util::FileStamp::path(&db_home.join("workbench.sqlite3")),
            util::FileStamp::path(&db_home.join("workbench.sqlite3-wal")),
        );
        let db_changed = db_stamp.0.is_none() || db_stamp != self.seen_db_stamp;
        self.seen_db_stamp = db_stamp;
        if changed || db_changed || matches!(self.dialog, Some(Dialog::Activity)) || !self.inbox.running().is_empty() {
            self.refresh_inbox();
        }
    }

    fn refresh(&mut self) {
        self.open[self.current].chat.refresh();
        self.bg_refresh = None;
        self.apply_sessions(session::all_sessions());
    }

    fn start_bg_refresh(&mut self) {
        if self.bg_refresh.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.bg_refresh = Some(rx);
        let notify = self.notify.clone();
        std::thread::spawn(move || {
            let sessions = session::all_sessions();
            if tx.send(sessions).is_ok() {
                notify();
            }
        });
    }

    pub(super) fn settings_snapshot(&mut self) -> &SettingsSnapshot {
        let signed_in = self.signed_in;
        self.settings_cache.get_or_insert_with(|| {
            let rtk_detail = format!("{} · Shorten long command results", tuning::rtk_status());
            let pxpipe_detail = format!("{} · Shorten Bash timing and exit lines", tuning::pxpipe_status());
            let chatgpt_detail = chatgpt_detail(auth::Store::default().active().filter(|_| signed_in));
            let copilot_ready = crate::runtime::copilot::ready();
            let status = crate::runtime::copilot::cached_status();
            let name = util::s(&status, "login");
            let copilot_detail = match (copilot_ready, name.is_empty()) {
                (true, false) => format!("Signed in as {}", util::clean(name)),
                (true, true) => "Configured through the SDK".into(),
                (false, _) => "Requires the official Copilot SDK".into(),
            };
            SettingsSnapshot { rtk_detail, pxpipe_detail, chatgpt_detail, copilot_ready, copilot_detail }
        })
    }

    fn chat(&self) -> &Chat {
        &self.open[self.current].chat
    }

    /// The folder of a new conversation started now: the shown conversation's, unless it is in no folder.
    fn here(&self) -> Option<PathBuf> {
        let c = self.chat();
        (!c.is_loose() && (c.project || c.dir.is_none())).then(|| c.cwd.clone())
    }

    /// Keep the conversations that are working or hold a draft, and the one shown; drop the others.
    fn tidy(&mut self) {
        let shown = self.chat().dir.clone();
        self.open.retain(|o| o.chat.busy() || o.has_draft() || (o.chat.dir.is_some() && o.chat.dir == shown));
    }

    fn show(&mut self, o: Open) {
        self.tidy();
        self.open.push(o);
        self.current = self.open.len() - 1;
    }

    /// Show a session, opening it unless it is open already.
    fn show_session(&mut self, dir: &Path) {
        self.inbox.open(dir);
        if let Some(i) = self.open.iter().position(|o| o.chat.dir.as_deref() == Some(dir)) {
            self.current = i;
            self.open[i].chat.refresh();
            return;
        }
        match Chat::open_desktop(dir, self.notify.clone()) {
            Ok(chat) => self.show(Open::new(chat)),
            Err(e) => self.say(format!("Cannot open the session: {e}"), true),
        }
    }

    /// A new conversation in *cwd*; None: in no folder.
    fn new_conversation(&mut self, cwd: Option<&Path>, ctx: &egui::Context) {
        self.model_preferences = model_preferences::ModelPreferences::load();
        let chat = match cwd {
            Some(c) => Chat::new_in(c, true),
            None => Chat::new_loose(Default::default()),
        };
        // a new conversation that was not written in yet is replaced, not kept beside the new one
        if self.chat().dir.is_none() && !self.open[self.current].has_draft() && !self.chat().busy() {
            self.open[self.current] = Open::new(chat);
        } else {
            self.show(Open::new(chat));
        }
        ctx.memory_mut(|m| m.request_focus(view::composer_id()));
    }

    fn add_folder(&mut self, ctx: &egui::Context) {
        let Some(dir) = rfd::FileDialog::new().set_title("Choose a project folder").pick_folder() else { return };
        if let Err(e) = store::list_project(&dir, true) {
            self.say(e, true);
        }
        self.settings = store::Settings::load();
        self.search = None;
        self.new_conversation(Some(&dir), ctx);
    }

    fn send(&mut self) {
        let o = &mut self.open[self.current];
        if o.imports.busy() || o.draft.is_empty() {
            return;
        }
        if o.chat.pending_model().is_some() {
            self.say("Wait for the model switch or stop this reply. Your draft is still here.", false);
            return;
        }
        if o.chat.dir.is_none() && !o.chat.is_loose() && session::trust(&o.chat.cwd).is_none() {
            let key = session::project_key(&o.chat.cwd);
            let shown = short_path(&key);
            self.dialog = Some(Dialog::Trust { cwd: o.chat.cwd.clone(), key, shown });
            return;
        }
        let first = o.chat.dir.is_none();
        if let Err(e) = o.chat.send_desktop(&o.draft, self.notify.clone(), self.settings.keep_running) {
            self.say(e, true);
            return;
        }
        o.draft = Draft::default();
        // worked in again: a folder taken off the list is a project of the sidebar again (as server.py)
        let cwd = o.chat.cwd.to_string_lossy().into_owned();
        if first && o.chat.project && self.settings.projects.hidden.contains(&cwd) {
            let _ = store::list_project(Path::new(&cwd), true);
            self.settings = store::Settings::load();
        }
        self.refresh();
    }

    fn model_source(&self) -> String {
        crate::models::scope(&self.chat().cfg)
    }

    fn models_for(&mut self, source: &str, force: bool) {
        if self.model_jobs.contains_key(source) || (!force && self.models.contains_key(source)) {
            return;
        }
        let cfg = self.chat().cfg.clone();
        let list = self.models.entry(source.to_owned()).or_default();
        if !force {
            if let Some(saved) = session::saved_models(&cfg) {
                list.models = saved;
                return;
            }
        }
        // The protocol alone (e.g. openai-chat) doesn't identify the endpoint, key or OAuth subscription.
        let notify = self.notify.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.model_jobs.insert(source.to_owned(), rx);
        list.loading = true;
        list.error = None;
        std::thread::spawn(move || {
            let _ = tx.send(crate::models::discover(&cfg).map_err(|e| e.message));
            notify();
        });
    }

    fn check_status(&mut self) {
        self.model_preferences = model_preferences::ModelPreferences::load();
        let ctx = self.notify.clone();
        self.status = Some(Job::run(&["status"], None, move || ctx()));
    }

    /// Collect finished background work.
    fn poll(&mut self) {
        self.poll_copilot();
        if let Some(error) = self.inbox.poll() {
            self.say(error, true);
        }
        let mut ended = false;
        let mut attachment_error = None;
        let shown = self.current;
        for (i, o) in self.open.iter_mut().enumerate() {
            if let Some(error) = o.imports.poll(&mut o.draft) {
                attachment_error = Some(error);
            }
            let changed = o.chat.poll();
            if changed {
                let before = &o.last_title;
                if *before != o.chat.title {
                    o.last_title.clone_from(&o.chat.title);
                    ended = true;
                }
            }
            o.chat.restore(&mut o.draft);
            if o.was_busy && !o.chat.busy() {
                ended = true;
                if i != shown {
                    if let Some(d) = &o.chat.dir {
                        self.inbox.finished(d);
                    }
                }
            }
            o.was_busy = o.chat.busy();
        }
        if let Some(error) = attachment_error {
            self.say(error, true);
        }
        if let Some(rx) = &self.bg_refresh {
            match rx.try_recv() {
                Ok(sessions) => {
                    self.bg_refresh = None;
                    self.open[self.current].chat.refresh();
                    self.apply_sessions(sessions);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.bg_refresh = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if ended {
            self.refresh();
        } else if util::now() - self.refreshed > 5.0 {
            self.start_bg_refresh();
        }
        self.model_jobs.retain(|source, rx| {
            let result = match rx.try_recv() {
                Ok(r) => r,
                Err(std::sync::mpsc::TryRecvError::Empty) => return true,
                Err(_) => Err("Could not load models. Refresh the list to retry.".into()),
            };
            let list = self.models.entry(source.clone()).or_default();
            list.loading = false;
            match result {
                Ok(names) if !names.is_empty() => list.models = names,
                Ok(_) => list.error = Some("No models listed by this connection.".into()),
                Err(e) => list.error = Some(e),
            }
            false
        });
        if self.status.as_ref().and_then(Job::finished).is_some() {
            self.status = None;
            self.signed_in = auth::Store::default().has_login();
            self.oauth = auth::oauth::OAuth::ALL.map(|p| auth::Store::default().has_oauth(p));
            self.saved_keys = auth::Store::default().api_keys().keys().cloned().collect();
            self.settings_cache = None;
        }
        if let Some((out, what)) = self.login.as_ref().and_then(|(j, w)| j.finished().map(|o| (o, *w))) {
            self.login = None;
            self.settings_cache = None;
            if out.ok
                && matches!(what, "CLIProxy" | "Codex OAuth" | "Claude OAuth" | "Claude Code OAuth" | "OpenCode Go")
                && self.chat().dir.is_none()
            {
                let chat = self.chat();
                let next = if chat.is_loose() {
                    Chat::new_loose(Default::default())
                } else {
                    Chat::new_in(&chat.cwd, chat.project)
                };
                self.open[self.current].chat = next;
            }
            self.say(if out.text().is_empty() { format!("{what}: done") } else { out.text() }, !out.ok);
            self.models.clear();
            self.model_jobs.clear();
            self.check_status();
        }
    }

    fn act(&mut self, actions: Vec<Action>, ctx: &egui::Context) {
        for a in actions {
            let i = self.current;
            match a {
                Action::Send => self.send(),
                Action::Attach => {
                    if let Some(files) = rfd::FileDialog::new().set_title("Attach files").pick_files() {
                        let files = files.into_iter().map(media::Import::Selected).collect();
                        self.open[i].imports.start(files, self.notify.clone());
                        ctx.memory_mut(|m| m.request_focus(view::composer_id()));
                    }
                }
                Action::Answer(id, answers) => {
                    if let Err(e) = self.open[i].chat.answer(&id, answers, self.notify.clone()) {
                        self.say(e, true);
                    }
                }
                Action::Stop => {
                    if let Err(e) = self.open[i].chat.try_stop() {
                        self.say(e, true);
                    }
                }
                Action::Connection(id, model) => {
                    if let Some(dir) = self.chat().dir.clone() {
                        match crate::chat::connection::Target::prepare(&id, &model) {
                            Ok(target) => self.dialog = Some(Dialog::Switch { dir, target }),
                            Err(e) => self.say(e, true),
                        }
                    } else {
                        match self.open[i].chat.choose_connection(&id, &model) {
                            Ok(()) => ctx.memory_mut(|m| m.request_focus(view::composer_id())),
                            Err(e) => self.say(e, true),
                        }
                    }
                }
                Action::Context => self.drawer.select(details::Tab::Context),
                Action::Model(m) => {
                    if m == self.chat().model() && self.chat().pending_model().is_none() {
                        continue;
                    }
                    if let Err(e) = self.open[i].chat.set_model(&m) {
                        self.say(e, true);
                    }
                }
                Action::FavoriteModel(model, on) => {
                    let cfg = &self.open[i].chat.cfg;
                    if let Err(e) = self.model_preferences.set_favorite(cfg, &model, on) {
                        self.say(e, true);
                    }
                }
                Action::DefaultModel(model) => {
                    let cfg = &self.open[i].chat.cfg;
                    match self.model_preferences.set_default(cfg, &model, self.open[i].chat.dir.is_none()) {
                        Ok(()) => {
                            for open in &mut self.open {
                                open.chat.refresh_default();
                            }
                            self.say(format!("{} is the default for new chats.", models::label(&model)), false);
                        }
                        Err(e) => self.say(e, true),
                    }
                }
                Action::Effort(e) => {
                    if let Err(e) = self.open[i].chat.set_effort(&e) {
                        self.say(e, true);
                    }
                }
                Action::RefreshModels => {
                    self.model_preferences = model_preferences::ModelPreferences::load();
                    let p = self.model_source();
                    self.models_for(&p, true);
                }
                Action::OpenSettings => self.open_settings(),
                Action::Rewind(dir, turn) => {
                    if self.open[i].chat.dir.as_ref() == Some(&dir) {
                        match self.open[i].chat.rewind_request(turn) {
                            Ok(req) => self.dialog = Some(Dialog::Rewind(Box::new(rewind::Review::new(req, ctx)))),
                            Err(e) => self.say(e, true),
                        }
                    }
                }
                Action::Fork(dir, turn) => {
                    if self.open[i].chat.dir.as_ref() == Some(&dir) {
                        let branch = self.open[i].chat.branch(turn);
                        self.open_branch(branch);
                    }
                }
                Action::WorkIn(dir) => {
                    let previous = &mut self.open[i];
                    if previous.chat.dir.is_none() && !previous.chat.busy() {
                        previous.chat.change_project(dir.as_deref());
                        ctx.memory_mut(|m| m.request_focus(view::composer_id()));
                    } else {
                        self.new_conversation(dir.as_deref(), ctx);
                    }
                }
                Action::AddFolder => self.add_folder(ctx),
            }
        }
    }

    fn open_branch(&mut self, result: Result<PathBuf, String>) {
        match result {
            Ok(new) => {
                self.refresh();
                self.show_session(&new);
            }
            Err(e) => self.say(e, true),
        }
    }

    fn open_workbench(&mut self, dir: Option<&Path>) {
        match crate::cli::workbench::launch(dir) {
            Ok(mut child) => {
                let notify = self.notify.clone();
                std::thread::spawn(move || {
                    let _ = child.wait();
                    notify();
                });
            }
            Err(e) => self.say(e, true),
        }
    }

    fn open_settings(&mut self) {
        self.preferences = communication::Preferences::load();
        self.tuning = tuning::Tuning::load().unwrap_or_default();
        self.tuning_stats = Default::default();
        self.settings_cache = None;
        self.dialog = Some(Dialog::Settings);
        self.check_status();
    }

    // ---- the sidebar --------------------------------------------------------------------------------------------

    fn sidebar(&mut self, ui: &mut Ui, p: &Palette) {
        let ctx = ui.ctx().clone();
        if MAC {
            drag_area(ui, Rect::from_min_size(ui.max_rect().min - egui::vec2(12.0, 46.0), egui::vec2(SIDEBAR, 40.0)));
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        // the brand (`.brand`): the logo, and the button that folds the sidebar away
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            ui.add(icons::logo(p.dark, 27.0));
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if view::icon_button(ui, "side", 16.0, 28.0, p.muted, "Hide the sidebar").clicked() {
                    self.sidebar = false;
                }
            });
        });
        ui.add_space(14.0);
        if nav_row(ui, "plus", "New conversation", "⌘N", NavLook::Primary, p).clicked() {
            let here = self.here();
            self.new_conversation(here.as_deref(), &ctx);
        }
        ui.add_space(3.0);
        if nav_row(ui, "search", "Search", "⌘K", NavLook::Plain, p).clicked() {
            self.dialog = Some(Dialog::Search(Default::default()));
        }
        ui.add_space(3.);
        let badge = self.inbox.badge().to_owned();
        if nav_row(ui, "activity", "Activity", &badge, NavLook::Plain, p).clicked() {
            self.open_activity();
        }
        ui.add_space(16.0);
        // the projects
        let mut resume = None;
        if self.search.is_none() {
            for (i, o) in self.open.iter().enumerate() {
                if i != self.current && o.chat.dir.is_none() && o.has_draft() {
                    let label = if o.imports.busy() { "Reading files…".into() } else { o.draft.label() };
                    let name = util::clip(label.lines().next().unwrap_or(""), 24);
                    if note_row(ui, &format!("Draft · {name}"), p).clicked() {
                        resume = Some(i);
                    }
                }
            }
        }
        if let Some(i) = resume {
            self.current = i;
            ctx.memory_mut(|m| m.request_focus(view::composer_id()));
        }
        let mut clicked = projects_heading(ui, p);
        if let Some(q) = &mut self.search {
            if project_filter(ui, q, p) {
                self.search = None;
            }
        }
        let query = self.search.as_deref().unwrap_or_default().trim().to_owned();
        let shown_cwd = (!self.chat().is_loose()).then(|| self.chat().cwd.clone());
        let current = self.chat().dir.clone();
        let mut busy = self.inbox.running().clone();
        busy.extend(self.open.iter().filter(|o| o.chat.busy()).filter_map(|o| o.chat.dir.clone()));
        let mut busy_sorted: Vec<PathBuf> = busy.iter().cloned().collect();
        busy_sorted.sort();
        let cache_hit = self.sidebar_cache.as_ref().is_some_and(|c| {
            c.key.sessions_rev == self.sessions_rev
                && c.key.sessions_len == self.sessions.len()
                && c.key.added_len == self.settings.projects.added.len()
                && c.key.hidden_len == self.settings.projects.hidden.len()
                && c.key.working_first == self.settings.working_first
                && c.key.query == query
                && c.key.shown_cwd == shown_cwd
                && c.key.busy == busy_sorted
        });
        if !cache_hit {
            let mut groups = store::projects(&self.sessions, &self.settings.projects, shown_cwd.as_deref());
            let loose = store::loose(&self.sessions);
            if !loose.is_empty() {
                groups.push(store::Project { path: None, name: "No project".into(), sessions: loose, missing: false });
            }
            let mut groups = store::filter(groups, &query);
            let working = if self.settings.working_first { store::take_working(&mut groups, &busy) } else { vec![] };
            self.sidebar_cache = Some(SidebarCache {
                key: SidebarKey {
                    sessions_rev: self.sessions_rev,
                    sessions_len: self.sessions.len(),
                    added_len: self.settings.projects.added.len(),
                    hidden_len: self.settings.projects.hidden.len(),
                    working_first: self.settings.working_first,
                    query: query.clone(),
                    shown_cwd: shown_cwd.clone(),
                    busy: busy_sorted,
                },
                groups,
                working,
            });
        }
        let SidebarCache { groups, working, .. } = self.sidebar_cache.as_ref().unwrap();
        let drafts: HashSet<PathBuf> =
            self.open.iter().filter(|o| o.has_draft() && !o.chat.busy()).filter_map(|o| o.chat.dir.clone()).collect();
        let now = util::now();
        let foot = 44.0;
        ScrollArea::vertical().max_height((ui.available_height() - foot).max(60.0)).auto_shrink([false, false]).show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if groups.is_empty() {
                    let text = if query.is_empty() { "Add a folder with + to start." } else { "Nothing found." };
                    ui.horizontal(|ui| {
                        ui.add_space(8.0);
                        ui.label(RichText::new(text).font(theme::secondary_font()).color(p.secondary));
                    });
                }
                let state = |row: &store::Row| RowState {
                    current: current.as_ref() == Some(&row.dir),
                    busy: busy.contains(&row.dir),
                    unread: self.inbox.unread(&row.dir),
                    draft: drafts.contains(&row.dir),
                };
                if !working.is_empty() {
                    for (name, row) in working {
                        if let Some(c) = session_row(ui, row, state(row), now, p, Some(name)) {
                            clicked = Some(c);
                        }
                    }
                    hairline(ui, p);
                }
                for g in groups {
                    let key = g.path.as_ref().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
                    let fold_id = Id::unique(("folded", &key));
                    let folded = query.is_empty() && ui.ctx().data(|d| d.get_temp::<bool>(fold_id).unwrap_or(false));
                    let here = g.path.is_some() && g.path == shown_cwd;
                    match project_head(ui, g, folded, here, p) {
                        Some(HeadClick::Toggle) => {
                            ui.ctx().data_mut(|d| d.insert_temp(fold_id, !folded));
                        }
                        Some(HeadClick::New) => clicked = Some(Click::New(g.path.clone())),
                        Some(HeadClick::Reveal) => {
                            if let Some(x) = &g.path {
                                reveal(x);
                            }
                        }
                        Some(HeadClick::Remove) => clicked = g.path.clone().map(Click::Remove),
                        None => {}
                    }
                    if !folded {
                        let all = self.unfolded.contains(&key) || !query.is_empty();
                        let n = if all { g.sessions.len() } else { g.sessions.len().min(store::MAX_LISTED) };
                        for r in &g.sessions[..n] {
                            if let Some(c) = session_row(ui, r, state(r), now, p, None) {
                                clicked = Some(c);
                            }
                        }
                        if g.sessions.is_empty() && !working.iter().any(|(name, _)| name == &g.name) {
                            note_row(ui, "No sessions yet", p);
                        } else if n < g.sessions.len() {
                            let more = format!("Show all {}", g.sessions.len());
                            if note_row(ui, &more, p).clicked() {
                                self.unfolded.insert(key.clone());
                            }
                        }
                    }
                    ui.add_space(6.0);
                }
                ui.add_space(8.0);
            },
        );
        // the foot (`.side-foot`): Settings
        ui.with_layout(egui::Layout::bottom_up(Align::Min), |ui| {
            let (rect, r) = ui.allocate_exact_size(egui::vec2(110.0, 34.0), Sense::click());
            let hot = r.hovered();
            if hot {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            icons::paint(
                ui,
                Rect::from_center_size(rect.left_center() + egui::vec2(18.0, 0.0), egui::vec2(16.0, 16.0)),
                "gear",
                16.0,
                p.muted,
            );
            ui.painter().text(
                rect.left_center() + egui::vec2(36.0, 0.0),
                egui::Align2::LEFT_CENTER,
                "Settings",
                theme::font(13.0),
                if hot { p.ink } else { p.soft },
            );
            if r.clicked() {
                clicked = Some(Click::Settings);
            }
        });
        match clicked {
            Some(Click::Open(d)) => self.show_session(&d),
            Some(Click::New(d)) => self.new_conversation(d.as_deref(), &ctx),
            Some(Click::AddFolder) => self.add_folder(&ctx),
            Some(Click::ScanRepos) => self.scan_repos(),
            Some(Click::Remove(d)) => {
                if let Err(e) = store::list_project(&d, false) {
                    self.say(e, true);
                }
                self.settings = store::Settings::load();
            }
            Some(Click::Settings) => self.open_settings(),
            Some(Click::SearchProjects) => {
                if self.search.take().is_none() {
                    self.pick(find::Target::Filter, &ctx);
                }
            }
            Some(Click::Menu(dir, title, what)) => self.session_action(&dir, &title, what),
            None => {}
        }
    }

    fn session_action(&mut self, dir: &Path, title: &str, what: MenuItem) {
        match what {
            MenuItem::Rename => self.dialog = Some(Dialog::Rename { dir: dir.to_path_buf(), text: title.to_string() }),
            MenuItem::Pin(on) => match set_flag(dir, "pinned", on) {
                Ok(()) => self.refresh(),
                Err(e) => self.say(e, true),
            },
            MenuItem::Archive(on) => match set_flag(dir, "archived", on) {
                Ok(()) => self.refresh(),
                Err(e) => self.say(e, true),
            },
            MenuItem::Fork => self.open_branch(session::fork(dir)),
            MenuItem::Workbench => self.open_workbench(Some(dir)),
            MenuItem::Export(html) => {
                let ext = if html { "html" } else { "md" };
                let name = format!("{}.{ext}", dir.file_name().unwrap_or_default().to_string_lossy());
                if let Some(target) = rfd::FileDialog::new().set_file_name(name).save_file() {
                    let contents =
                        if html { crate::export::export_html(dir) } else { session::export_markdown(dir, 60) };
                    match std::fs::write(&target, contents) {
                        Ok(()) => self.say(format!("Exported to {}", target.display()), false),
                        Err(e) => self.say(e.to_string(), true),
                    }
                }
            }
            MenuItem::Reveal => reveal(dir),
            MenuItem::Trash => self.dialog = Some(Dialog::Delete { dir: dir.to_path_buf(), title: title.to_string() }),
        }
    }

    // ---- the main area ------------------------------------------------------------------------------------------

    /// The header (`#head`): the project above the title, and the conversation's menu.
    fn header(&mut self, ui: &mut Ui, p: &Palette) {
        if MAC {
            drag_area(ui, ui.max_rect());
        }
        let chat = self.chat();
        let project = if chat.is_loose() || !chat.project {
            String::new()
        } else {
            chat.cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        };
        let started = chat.dir.is_some();
        let title = if chat.title.is_empty() { "New conversation".to_string() } else { chat.title.clone() };
        let dir = chat.dir.clone();
        let mut chosen: Option<MenuItem> = None;
        let rect = ui.max_rect();
        let mut left = rect.left();
        ui.horizontal_centered(|ui| {
            if !self.sidebar {
                if MAC {
                    ui.add_space(70.0);
                }
                if view::icon_button(ui, "side", 16.0, 28.0, p.muted, "Show the sidebar").clicked() {
                    self.sidebar = true;
                }
                left = ui.cursor().left() + 8.0;
            }
            if let Some(d) = dir.as_deref() {
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    let r = view::icon_button(ui, "moreVertical", 16.0, 28.0, p.muted, "");
                    view::menu(&r, p).width(SESSION_MENU_WIDTH).show(|ui| {
                        let cached_flags = self.sessions.iter().find(|i| i.path == d).map(|i| {
                            (
                                i.data.get("pinned").and_then(|x| x.as_bool()).unwrap_or(false),
                                i.data.get("archived").and_then(|x| x.as_bool()).unwrap_or(false),
                            )
                        });
                        let (pinned, archived) =
                            cached_flags.unwrap_or_else(|| (flag_of(d, "pinned"), flag_of(d, "archived")));
                        chosen = session_menu(ui, pinned, archived);
                    });
                    let tint = if self.drawer.open { p.violet } else { p.muted };
                    if view::icon_button(ui, "panel", 16., 28., tint, "Changes and context").clicked() {
                        self.drawer.toggle();
                    }
                });
            }
        });
        // the project over the title, both centred on the header's middle (`.head-context`)
        let width = (rect.right() - left - 82.0).max(60.0);
        let title_g = ui.fonts_mut(|f| {
            f.layout_job(egui::text::LayoutJob {
                wrap: egui::text::TextWrapping::truncate_at_width(width),
                ..egui::text::LayoutJob::single_section(
                    title.clone(),
                    egui::TextFormat::simple(theme::font_medium(14.0), p.ink),
                )
            })
        });
        let crumb = (started && !project.is_empty())
            .then(|| ui.fonts_mut(|f| f.layout_job(view::line(&project, theme::secondary_font(), p.secondary, width))));
        let height = title_g.size().y + crumb.as_ref().map_or(0.0, |c| c.size().y + 2.0);
        let mut y = rect.center().y - height / 2.0;
        if let Some(c) = crumb {
            let h = c.size().y;
            ui.painter().galley(egui::pos2(left, y), c, p.secondary);
            y += h + 2.0;
        }
        ui.painter().galley(egui::pos2(left, y), title_g, p.ink);
        if let (Some(what), Some(dir)) = (chosen, dir) {
            self.session_action(&dir, &title, what);
        }
    }

    /// A conversation not started yet (`.welcome`): the logo, the tagline, the folder, and the composer, centred.
    fn welcome(&mut self, ui: &mut Ui, source: &str, models: &ModelList, actions: &mut Vec<Action>, p: &Palette) {
        // On short windows leave room for the draft, its attachments and the send controls.
        let compact = ui.available_height() < 600.0;
        let height = 86.0 + 22.0 + 52.0 + 40.0 + 30.0 + 26.0 + 130.0;
        ui.add_space(if compact { 16.0 } else { (ui.available_height() - height) / 2.0 - 20.0 });
        ui.vertical_centered(|ui| {
            if compact {
                ui.add(icons::logo(p.dark, 52.0));
                ui.add_space(12.0);
            } else {
                ui.add(icons::logo(p.dark, 86.0));
                ui.add_space(22.0);
                ui.add(icons::tagline(52.0));
                ui.add_space(40.0);
            }
            self.work_in(ui, actions, p);
        });
        ui.add_space(if compact { 12.0 } else { 26.0 });
        view::column(ui, 32.0, |ui| {
            let o = &mut self.open[self.current];
            let prefs = self.model_preferences.picker(source, &o.chat.cfg);
            view::composer(ui, &o.chat, &mut o.draft, o.imports.busy(), models, prefs, actions);
        });
    }

    /// "Work in textkit ⌄" (`.welcome .where`): the folder of the conversation, and the others to choose from.
    fn work_in(&mut self, ui: &mut Ui, actions: &mut Vec<Action>, p: &Palette) {
        let chat = self.chat();
        let loose = chat.is_loose();
        let name = if loose {
            "no project".to_string()
        } else {
            chat.cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        };
        let lead = ui.fonts_mut(|f| f.layout_no_wrap("Work in ".into(), theme::font(14.5), p.muted));
        let bold = ui.fonts_mut(|f| f.layout_no_wrap(name, theme::font_semibold(14.5), p.ink));
        let w = 16.0 + 8.0 + lead.size().x + bold.size().x + 8.0 + 13.0 + 28.0;
        let (rect, r) = ui.allocate_exact_size(egui::vec2(w, 30.0), Sense::click());
        r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, format!("Work in {}", bold.text())));
        view::focus_ring(ui, &r, p);
        if r.hovered() {
            ui.painter().rect_filled(rect, 8.0, p.hover);
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let cy = rect.center().y;
        let mut x = rect.left() + 14.0;
        icons::paint(
            ui,
            Rect::from_center_size(egui::pos2(x + 8.0, cy), egui::vec2(16.0, 16.0)),
            "folder",
            16.0,
            p.soft,
        );
        x += 24.0;
        let lw = lead.size().x;
        ui.painter().galley(egui::pos2(x, cy - lead.size().y / 2.0), lead, p.muted);
        x += lw;
        let bw = bold.size().x;
        ui.painter().galley(egui::pos2(x, cy - bold.size().y / 2.0), bold, p.ink);
        x += bw + 8.0;
        icons::paint(
            ui,
            Rect::from_center_size(egui::pos2(x + 6.5, cy), egui::vec2(13.0, 13.0)),
            "down",
            13.0,
            p.faint,
        );
        let r = r.on_hover_text(if loose {
            "A folder of its own, made for this conversation".into()
        } else {
            chat.cwd.display().to_string()
        });
        let current = (!loose).then(|| chat.cwd.clone());
        let menu = view::menu(&r, p).width(280.0);
        // The toggle takes effect in show. Focus the checked choice once, not as the user scrolls away.
        let opening = !menu.is_open();
        menu.show(|ui| {
            let cached_projects = self.sidebar_cache.as_ref().filter(|c| {
                c.key.sessions_rev == self.sessions_rev
                    && c.key.sessions_len == self.sessions.len()
                    && c.key.added_len == self.settings.projects.added.len()
                    && c.key.hidden_len == self.settings.projects.hidden.len()
                    && c.key.query.is_empty()
                    && c.key.shown_cwd == current
            });
            let owned;
            let projects: &[store::Project] = match cached_projects {
                Some(c) => &c.groups,
                None => {
                    owned = store::projects(&self.sessions, &self.settings.projects, current.as_deref());
                    &owned
                }
            };
            let choice = |ui: &mut Ui, name: &str, selected: bool| {
                let row = view::menu_row(ui, name, selected, p.ink);
                if opening && selected {
                    row.request_focus();
                }
                row.widget_info(|| egui::WidgetInfo::selected(egui::Role::MenuItemRadio, true, selected, name));
                row
            };
            let room = (ui.ctx().content_rect().height() - 130.0).clamp(64.0, 300.0);
            overlay_scroll(room).animated(false).show(ui, |ui| {
                for g in projects.iter().filter(|g| !g.missing) {
                    let Some(path) = &g.path else { continue };
                    let row = choice(ui, &g.name, current.as_ref() == Some(path));
                    if row.gained_focus() {
                        row.scroll_to_me(None);
                    }
                    if row.on_hover_text(path.display().to_string()).clicked() {
                        actions.push(Action::WorkIn(Some(path.clone())));
                        ui.close();
                    }
                }
            });
            if choice(ui, "No project", loose).clicked() {
                actions.push(Action::WorkIn(None));
                ui.close();
            }
            hairline(ui, p);
            let label = "Choose a folder…";
            let choose = view::menu_row(ui, label, false, p.soft);
            choose.widget_info(|| egui::WidgetInfo::labeled(egui::Role::MenuItem, true, label));
            if choose.clicked() {
                actions.push(Action::AddFolder);
                ui.close();
            }
            if ui.input(|i| i.key_pressed(Key::Escape)) {
                r.request_focus();
            }
        });
    }

    // ---- dialogs ------------------------------------------------------------------------------------------------

    fn dialogs(&mut self, ui: &mut Ui, p: &Palette) {
        let Some(dialog) = self.dialog.take() else { return };
        let ctx = ui.ctx().clone();
        let mut keep = true;
        let frame = Frame::new()
            .fill(p.raised)
            .stroke(Stroke::new(1.0, p.hair))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::symmetric(22, 20))
            .shadow(egui::Shadow { offset: [0, 10], blur: 30, spread: 0, color: Color32::from_black_alpha(60) });
        let modal = egui::Modal::new(Id::unique(("dialog", std::mem::discriminant(&dialog)))).frame(frame);
        let dialog = match dialog {
            Dialog::Rename { dir, mut text } => {
                let r = modal.show(&ctx, |ui| {
                    ui.set_width(436.0);
                    title(ui, "Rename the conversation", p);
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut text)
                            .font(theme::font(14.0))
                            .margin(Margin::symmetric(10, 7))
                            .desired_width(f32::INFINITY),
                    );
                    edit.request_focus();
                    ui.add_space(16.0);
                    button_row(ui, |ui| {
                        let save = button(ui, "Rename", true, p) || ui.input(|i| i.key_pressed(Key::Enter));
                        if button(ui, "Cancel", false, p) {
                            keep = false;
                        }
                        if save && !text.trim().is_empty() {
                            match session::set_title(&dir, text.trim()) {
                                Ok(()) => {
                                    for o in &mut self.open {
                                        if o.chat.dir.as_deref() == Some(dir.as_path()) {
                                            o.chat.title = text.trim().to_string();
                                        }
                                    }
                                    self.refresh();
                                }
                                Err(e) => self.say(e.to_string(), true),
                            }
                            keep = false;
                        }
                    });
                });
                if r.should_close() {
                    keep = false;
                }
                Dialog::Rename { dir, text }
            }
            Dialog::Delete { dir, title: name } => {
                let r = modal.show(&ctx, |ui| {
                    ui.set_width(436.0);
                    title(ui, "Move to the trash?", p);
                    let trash = auth::home().join("trash");
                    let text = format!("“{name}” goes to {}. You can move it back from there.", trash.display());
                    body(ui, &text, p);
                    ui.add_space(16.0);
                    button_row(ui, |ui| {
                        let go = button(ui, "Move to the trash", true, p);
                        if button(ui, "Cancel", false, p) {
                            keep = false;
                        }
                        if go {
                            let working =
                                self.open.iter().any(|o| o.chat.dir.as_deref() == Some(&*dir) && o.chat.busy());
                            if working {
                                self.say("The model is working in it. Stop it first.", true);
                            } else {
                                match session::trash(&dir) {
                                    Ok(_) => {
                                        // the conversation shown is replaced by a new one in its folder
                                        let here = self.here();
                                        self.open.retain(|o| o.chat.dir.as_deref() != Some(dir.as_path()));
                                        let chat = match &here {
                                            Some(c) => Chat::new_in(c, true),
                                            None => Chat::new_loose(Default::default()),
                                        };
                                        self.open.push(Open::new(chat));
                                        self.current = self.open.len() - 1;
                                        self.refresh();
                                    }
                                    Err(e) => self.say(e, true),
                                }
                            }
                            keep = false;
                        }
                    });
                });
                if r.should_close() {
                    keep = false;
                }
                Dialog::Delete { dir, title: name }
            }
            Dialog::Switch { dir, target } => {
                let mut switch = false;
                let mut new = false;
                let r = modal.show(&ctx, |ui| {
                    ui.set_width(436.0);
                    title(ui, &format!("Switch to {}?", target.name), p);
                    body(ui, &format!("{} · {}", target.host, target.model), p);
                    ui.add_space(8.0);
                    body(
                        ui,
                        "Your next message will share this chat’s history, including tool results and images, \
                        with this connection. Start a new chat instead to keep the history here.",
                        p,
                    );
                    if self.chat().busy() {
                        ui.add_space(6.0);
                        body(ui, "The current reply will finish on the original connection.", p);
                    }
                    ui.add_space(16.0);
                    button_row(ui, |ui| {
                        switch = button(ui, "Switch in this chat", true, p);
                        new = button(ui, "New chat", false, p);
                        if button(ui, "Cancel", false, p) {
                            keep = false;
                        }
                    });
                });
                if r.should_close() || self.chat().dir.as_ref() != Some(&dir) {
                    keep = false;
                } else if switch || new {
                    keep = false;
                    let result = if new {
                        let mut chat = match self.here() {
                            Some(cwd) => Chat::new_in(&cwd, true),
                            None => Chat::new_loose(Default::default()),
                        };
                        chat.choose_connection(&target.id, &target.model).map(|()| self.show(Open::new(chat)))
                    } else {
                        self.open[self.current].chat.switch_connection(target.clone())
                    };
                    match result {
                        Ok(()) => ctx.memory_mut(|m| m.request_focus(view::composer_id())),
                        Err(e) => self.say(e, true),
                    }
                }
                Dialog::Switch { dir, target }
            }
            Dialog::Trust { cwd, key, shown } => {
                let mut answer: Option<bool> = None;
                let r = modal.show(&ctx, |ui| {
                    ui.set_width(436.0);
                    title(ui, "Do you trust the files in this folder?", p);
                    ui.add_space(6.0);
                    Frame::new()
                        .fill(p.side)
                        .stroke(Stroke::new(1.0, p.hair))
                        .corner_radius(CornerRadius::same(9))
                        .inner_margin(Margin::symmetric(11, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                icons::icon(ui, "folder", 15.0, p.muted);
                                let text = RichText::new(&shown).font(theme::mono(12.5)).color(p.soft);
                                ui.add(egui::Label::new(text).wrap()).on_hover_text(&key);
                            });
                        });
                    ui.add_space(8.0);
                    body(
                        ui,
                        "Either way, commands run with your permissions: FreehandR has no sandbox. \
                         Use a container for code you do not trust.",
                        p,
                    );
                    ui.add_space(14.0);
                    ui.spacing_mut().item_spacing.y = 6.0;
                    if choice(ui, "Yes, I trust this folder", "Its AGENTS.md and project skills are loaded", p) {
                        answer = Some(true);
                    }
                    if choice(ui, "No", "Its AGENTS.md and project skills are left out", p) {
                        answer = Some(false);
                    }
                });
                if r.should_close() {
                    keep = false;
                }
                if let Some(trusted) = answer {
                    keep = false;
                    match session::set_trust(&cwd, trusted) {
                        Ok(()) => self.send(),
                        Err(e) => self.say(e, true),
                    }
                }
                Dialog::Trust { cwd, key, shown }
            }
            Dialog::Repos(mut picker) => {
                let r = modal.show(&ctx, |ui| picker.show(ui, p));
                keep = !r.should_close();
                if keep && r.inner {
                    let paths = picker.selected();
                    match store::list_projects(&paths, true) {
                        Ok(()) => {
                            self.settings = store::Settings::load();
                            self.search = None;
                            self.sidebar = true;
                            let noun = if paths.len() == 1 { "project" } else { "projects" };
                            self.say(format!("Added {} {noun}", paths.len()), false);
                            keep = false;
                        }
                        Err(error) => self.say(error, true),
                    }
                }
                Dialog::Repos(picker)
            }
            Dialog::Rewind(mut review) => {
                let r = modal.show(&ctx, |ui| review.show(ui, p));
                keep = !r.should_close() && !r.inner;
                if !r.should_close() {
                    if let Some((plan, scope)) = review.take() {
                        self.apply_rewind(plan, scope, &ctx);
                        keep = false;
                    }
                }
                Dialog::Rewind(review)
            }
            Dialog::Activity => {
                let r = modal.show(&ctx, |ui| self.activity(ui, p));
                keep = !r.should_close() && !r.inner;
                Dialog::Activity
            }
            Dialog::Search(mut search) => {
                let r = modal.show(&ctx, |ui| self.find(&mut search, ui, p));
                if r.should_close() {
                    keep = false;
                } else if let Some(target) = r.inner {
                    keep = false;
                    self.pick(target, &ctx);
                }
                Dialog::Search(search)
            }
            Dialog::Settings => {
                let r = modal.show(&ctx, |ui| self.settings_page(ui, &mut keep, p));
                if r.should_close() {
                    keep = false;
                }
                if !keep {
                    self.device = None;
                    self.consent = false;
                }
                Dialog::Settings
            }
        };
        if keep && self.dialog.is_none() {
            self.dialog = Some(dialog);
        }
    }

    /// Settings (`.settings`): grouped rows, each a label on the left and its control on the right.
    fn settings_page(&mut self, ui: &mut Ui, keep: &mut bool, p: &Palette) {
        ui.set_width(560.0);
        ui.allocate_ui_with_layout(egui::vec2(560.0, 30.0), egui::Layout::left_to_right(Align::Center), |ui| {
            ui.label(RichText::new("Settings").font(theme::font_semibold(15.5)).color(p.ink));
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if view::icon_button(ui, "close", 16.0, 28.0, p.muted, "Close (Esc)").clicked() {
                    *keep = false;
                }
            });
        });
        // the dialog stays inside the window: its head stays, the rest scrolls
        let room = (ui.ctx().content_rect().height() - 64.0 - 40.0 - 30.0).max(160.0);
        overlay_scroll(room).show(ui, |ui| {
            ui.set_width(560.0);
            self.settings_body(ui, p);
        });
    }

    fn desktop_toggle(&mut self, ui: &mut Ui, label: &str, detail: &str, key: &str, on: bool, p: &Palette) {
        if toggle_changed(ui, label, detail, on, p) {
            match session::save_setting(key, json!(!on)) {
                Ok(()) => self.settings = store::Settings::load(),
                Err(e) => self.say(e, true),
            }
        }
    }

    fn settings_body(&mut self, ui: &mut Ui, p: &Palette) {
        group_label(ui, "Appearance", p);
        group(ui, p, |ui| {
            let mut theme_choice = self.settings.theme.clone();
            setting_row(ui, "Theme", p, |ui| {
                segmented(ui, &mut theme_choice, &[("system", "System"), ("light", "Light"), ("dark", "Dark")], p)
            });
            if theme_choice != self.settings.theme {
                match session::save_setting("web_theme", json!(theme_choice)) {
                    Ok(()) => {
                        theme::apply(ui.ctx(), &theme_choice);
                        self.settings.theme = theme_choice;
                    }
                    Err(e) => self.say(e, true),
                }
            }
            hairline(ui, p);
            let mut thinking = self.settings.thinking.clone();
            setting_row(ui, "Thinking", p, |ui| {
                segmented(ui, &mut thinking, &[("off", "Off"), ("titles", "Titles"), ("full", "Full")], p)
            });
            if thinking != self.settings.thinking {
                match session::save_setting("show_thinking", json!(thinking)) {
                    Ok(()) => self.settings.thinking = thinking,
                    Err(e) => self.say(e, true),
                }
            }
        });
        group_label(ui, "Desktop", p);
        group(ui, p, |ui| {
            self.desktop_toggle(
                ui,
                "Working threads on top",
                "Show active threads above every project",
                "app_working_first",
                self.settings.working_first,
                p,
            );
            hairline(ui, p);
            self.desktop_toggle(
                ui,
                "Keep running after quit",
                "Let new turns finish in the background",
                "app_keep_running",
                self.settings.keep_running,
                p,
            );
        });
        self.communication(ui, p);
        group_label(ui, "Token savings · FreehandR only", p);
        let (rtk_detail, pxpipe_detail, chatgpt_detail) = {
            let snap = self.settings_snapshot();
            (snap.rtk_detail.clone(), snap.pxpipe_detail.clone(), snap.chatgpt_detail.clone())
        };
        group(ui, p, |ui| {
            let rtk = toggle_changed(ui, "RTK", &rtk_detail, self.tuning.rtk, p).then_some(!self.tuning.rtk);
            hairline(ui, p);
            let pxpipe =
                toggle_changed(ui, "PXPipe", &pxpipe_detail, self.tuning.pxpipe, p).then_some(!self.tuning.pxpipe);
            hairline(ui, p);
            let detail = "30 days of counts on this device. No prompts or uploads.";
            let record = toggle_changed(ui, "Local telemetry", detail, self.tuning.telemetry, p)
                .then_some(!self.tuning.telemetry);
            if rtk.is_some() || pxpipe.is_some() || record.is_some() {
                match tuning::Tuning::save(rtk, pxpipe, record) {
                    Ok(()) => {
                        self.tuning = tuning::Tuning::load().unwrap_or_default();
                        self.tuning_stats.invalidate();
                        self.settings_cache = None;
                    }
                    Err(e) => self.say(e, true),
                }
            }
            Frame::new().inner_margin(Margin::symmetric(14, 4)).show(ui, |ui| {
                body(
                    ui,
                    "RTK keeps the original log. PXPipe receives numbers and the model name only, \
                    for GPT-6.3 Astra and GPT-6.2 Sol on ChatGPT or CLIProxy.",
                    p,
                );
                self.tuning_stats.show(ui, self.open[self.current].chat.dir.as_deref(), p);
            });
        });
        group_label(ui, "ChatGPT", p);
        let working = self.login.is_some() || self.device.is_some();
        group(ui, p, |ui| {
            detail_row(ui, "ChatGPT plan", &chatgpt_detail, p, |ui| {
                ui.add_enabled_ui(!working, |ui| {
                    let (label, args, what) = chatgpt_action(self.signed_in);
                    if button(ui, label, false, p) {
                        let ctx = self.notify.clone();
                        self.login = Some((Job::run(args, None, move || ctx()), what));
                    }
                });
            });
        });
        group_label(ui, "Subscription sign-in", p);
        group(ui, p, |ui| {
            for (i, provider) in auth::oauth::OAuth::ALL.into_iter().enumerate() {
                let signed = self.oauth[i];
                let (detail, action) = match (provider, signed) {
                    (auth::oauth::OAuth::ClaudeCode, true) => ("Linked to Claude Code", "Disconnect"),
                    (auth::oauth::OAuth::ClaudeCode, false) => ("Use the installed CLI for new chats", "Connect"),
                    (_, true) => ("Signed in", "Sign out"),
                    (_, false) => ("Sign in and use for new chats", "Sign in"),
                };
                detail_row(ui, provider.label(), detail, p, |ui| {
                    ui.add_enabled_ui(!working, |ui| {
                        if button(ui, action, !signed, p) {
                            let ctx = self.notify.clone();
                            let args: &[&str] = if signed {
                                &["logout", provider.id()]
                            } else {
                                &["login", provider.id(), "--default"]
                            };
                            let job = Job::run(args, None, move || ctx());
                            self.login = Some((job, if signed { "Sign out" } else { provider.label() }));
                        }
                    });
                });
            }
        });
        if let Some((_, what)) = &self.login {
            ui.horizontal(|ui| {
                ui.add_space(4.0);
                ui.add(egui::Spinner::new().size(12.0).color(p.faint));
                let text = if matches!(
                    *what,
                    "ChatGPT sign-in" | "Codex OAuth" | "Claude OAuth" | "Claude Code OAuth" | "OpenCode Go"
                ) {
                    "Finish the sign-in in your browser…"
                } else {
                    "Working…"
                };
                ui.label(RichText::new(text).font(theme::font(12.5)).color(p.muted));
            });
        }
        self.copilot_row(ui, p);
        group_label(ui, "Cloud account", p);
        group(ui, p, |ui| {
            // Azure's address needs a resource name, which the terminal and the browser workbench ask for.
            detail_row(ui, "Amazon Bedrock", "Your AWS CLI sign-in, for new chats", p, |ui| {
                ui.add_enabled_ui(!working, |ui| {
                    if button(ui, "Use AWS sign-in", false, p) {
                        let ctx = self.notify.clone();
                        let job = Job::run(&["login", "bedrock", "--auth", "aws", "--default"], None, move || ctx());
                        self.login = Some((job, "AWS sign-in"));
                    }
                });
            });
        });
        group_label(ui, "Local model pool", p);
        group(ui, p, |ui| {
            detail_row(ui, "CLIProxy", &crate::runtime::cliproxy::base(), p, |ui| {
                ui.add_enabled_ui(!working, |ui| {
                    if button(ui, "Use for new chats", false, p) {
                        let ctx = self.notify.clone();
                        let job = Job::run(&["login", "cliproxy", "--default"], None, move || ctx());
                        self.login = Some((job, "CLIProxy"));
                    }
                });
            });
        });
        group_label(ui, "API keys", p);
        group(ui, p, |ui| {
            let env_set = |name: &str| std::env::var(name).is_ok_and(|v| !v.is_empty());
            let saved_keys = self.saved_keys.clone();
            let services: Vec<_> = keyed_services().collect();
            let has_key = |i: usize| key_state(services[i].1, &saved_keys, env_set) != KeyState::Missing;
            for i in listed_services(self.key_open, has_key) {
                let (svc, env) = services[i];
                let service = svc.name;
                let state = key_state(env, &self.saved_keys, env_set);
                let typing = self.key_open == Some(i);
                let note = match state {
                    KeyState::Saved => "Key saved".to_string(),
                    KeyState::Environment => format!("From {env}"),
                    KeyState::Missing => "No key".to_string(),
                };
                detail_row(ui, svc.label, &note, p, |ui| {
                    ui.add_enabled_ui(!working, |ui| match state {
                        KeyState::Saved => {
                            if button(ui, "Remove", false, p) {
                                let ctx = self.notify.clone();
                                self.login = Some((Job::run(&["logout", service], None, move || ctx()), "API key"));
                            }
                        }
                        _ if typing => {}
                        _ => {
                            if button(ui, "Add a key", false, p) {
                                self.key_open = Some(i);
                                self.key_text.clear();
                            }
                        }
                    });
                });
                if typing {
                    self.key_form(ui, i, working, p);
                }
                hairline(ui, p);
            }
            detail_row(ui, "More services", "Groq, xAI, Mistral, Bedrock, Azure, Kimi, Qwen…", p, |ui| {
                let mut pick: Option<usize> = None;
                egui::ComboBox::from_id_salt("key-service")
                    .selected_text(RichText::new("Choose…").font(theme::font(13.0)))
                    .width(190.0)
                    .show_ui(ui, |ui| {
                        for (i, (s, _)) in services.iter().enumerate().skip(COMMON_SERVICES) {
                            if ui.selectable_label(false, s.label).clicked() {
                                pick = Some(i);
                            }
                        }
                    });
                if let Some(i) = pick {
                    self.key_open = Some(i);
                    self.key_text.clear();
                }
            });
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            let note = "Keys are saved in auth.json in Freehand's folder, readable only by you.";
            ui.add(egui::Label::new(RichText::new(note).font(theme::font(12.0)).color(p.faint)).wrap());
            ui.add_space(8.0);
        });
        ui.add_space(14.0);
        let about = format!(
            "FreehandR {} · sessions and settings in {}",
            crate::runtime::agent::RUST_VERSION,
            auth::home().display()
        );
        ui.label(RichText::new(about).font(theme::font(11.5)).color(p.faint));
    }
}

impl App {
    /// The key of the service at *i* being typed: the field, Save and Cancel, and whether new conversations use it.
    fn key_form(&mut self, ui: &mut Ui, i: usize, working: bool, p: &Palette) {
        let Some((svc, env)) = keyed_services().nth(i) else { return };
        let service = svc.name;
        ui.horizontal(|ui| {
            ui.add_space(14.0);
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.key_text)
                    .password(true)
                    .hint_text(RichText::new(env).color(p.faint))
                    .font(theme::font(13.0))
                    .margin(Margin::symmetric(10, 6))
                    .desired_width(ui.available_width() - 190.0),
            );
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(14.0);
                ui.spacing_mut().item_spacing.x = 8.0;
                let ready = !self.key_text.trim().is_empty() && !working;
                let save = ui.add_enabled_ui(ready, |ui| button(ui, "Save", true, p)).inner || (enter && ready);
                if button(ui, "Cancel", false, p) {
                    self.key_open = None;
                    self.key_text.clear();
                }
                if save {
                    let mut args = vec!["login", service];
                    if self.key_default {
                        args.push("--default");
                    }
                    // the key goes to the child on its standard input, never on its command line
                    let key = std::mem::take(&mut self.key_text).trim().to_string();
                    let ctx = self.notify.clone();
                    self.login = Some((Job::run(&args, Some(key), move || ctx()), "API key"));
                    self.key_open = None;
                }
            });
        });
        ui.horizontal(|ui| {
            ui.add_space(14.0);
            ui.checkbox(&mut self.key_default, RichText::new("Use it for new conversations").font(theme::font(13.0)));
        });
        ui.add_space(4.0);
    }
}

/// How many of the services with keys are always listed in the settings; the rest are under "More services".
const COMMON_SERVICES: usize = 5;

#[derive(Debug, PartialEq)]
enum KeyState {
    /// saved in auth.json
    Saved,
    /// not saved, but set in the environment
    Environment,
    Missing,
}

/// Where the key named *env* comes from.
fn key_state(env: &str, saved: &HashSet<String>, env_set: impl Fn(&str) -> bool) -> KeyState {
    if saved.contains(env) {
        KeyState::Saved
    } else if env_set(env) {
        KeyState::Environment
    } else {
        KeyState::Missing
    }
}

/// The services the settings list, as indexes into keyed_services(): the common ones, then every other one that has a
/// key, then the one whose key is being typed.
fn listed_services(open: Option<usize>, has_key: impl Fn(usize) -> bool) -> Vec<usize> {
    let mut list: Vec<usize> = (0..COMMON_SERVICES).collect();
    list.extend((COMMON_SERVICES..keyed_services().count()).filter(|i| has_key(*i)));
    if let Some(i) = open.filter(|i| !list.contains(i)) {
        list.push(i);
    }
    list
}

#[derive(Clone, Copy, PartialEq)]
enum MenuItem {
    Rename,
    Pin(bool),
    Archive(bool),
    Fork,
    Workbench,
    Export(bool),
    Reveal,
    Trash,
}

enum Click {
    Open(PathBuf),
    New(Option<PathBuf>),
    AddFolder,
    ScanRepos,
    SearchProjects,
    Remove(PathBuf),
    Settings,
    Menu(PathBuf, String, MenuItem),
}

enum HeadClick {
    Toggle,
    New,
    Reveal,
    Remove,
}

#[derive(Clone, Copy)]
struct RowState {
    current: bool,
    busy: bool,
    unread: bool,
    draft: bool,
}

#[derive(PartialEq)]
enum NavLook {
    Primary,
    Plain,
}

/// A conversation's menu (rename, pin, fork, export, …); the item chosen, if any.
fn session_menu(ui: &mut Ui, pinned: bool, archived: bool) -> Option<MenuItem> {
    let p = theme::pal(ui);
    let mut chosen = None;
    let items = [
        ("Rename…", MenuItem::Rename),
        (if pinned { "Unpin" } else { "Pin" }, MenuItem::Pin(!pinned)),
        ("Fork into a new conversation", MenuItem::Fork),
        ("Open in workbench", MenuItem::Workbench),
        ("Export as HTML…", MenuItem::Export(true)),
        ("Export as Markdown…", MenuItem::Export(false)),
        ("Show the session folder", MenuItem::Reveal),
        (if archived { "Unarchive" } else { "Archive" }, MenuItem::Archive(!archived)),
    ];
    for (text, item) in items {
        if archived && matches!(item, MenuItem::Pin(_)) {
            continue;
        }
        if view::menu_row(ui, text, false, p.ink).clicked() {
            chosen = Some(item);
            ui.close();
        }
    }
    hairline(ui, &p);
    if view::menu_row(ui, "Move to the trash…", false, p.red).clicked() {
        chosen = Some(MenuItem::Trash);
        ui.close();
    }
    chosen
}

/// A row of the sidebar's first buttons (`.new`, `.nav-action`): icon, words, and the key that does the same.
fn nav_row(ui: &mut Ui, icon: &str, text: &str, kbd: &str, look: NavLook, p: &Palette) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 36.0), Sense::click());
    let primary = look == NavLook::Primary;
    let fill = if primary { Some(if r.hovered() { p.hover } else { p.press }) } else { r.hovered().then_some(p.hover) };
    if let Some(f) = fill {
        ui.painter().rect_filled(rect, 8.0, f);
    }
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let cy = rect.center().y;
    icons::paint(
        ui,
        Rect::from_center_size(egui::pos2(rect.left() + 18.0, cy), egui::vec2(16.0, 16.0)),
        icon,
        16.0,
        p.muted,
    );
    let (font, color) = if primary {
        (theme::font_medium(13.0), p.ink)
    } else {
        (theme::font(13.0), if r.hovered() { p.ink } else { p.soft })
    };
    ui.painter().text(egui::pos2(rect.left() + 36.0, cy), egui::Align2::LEFT_CENTER, text, font, color);
    let right = egui::pos2(rect.right() - 10.0, cy);
    ui.painter().text(right, egui::Align2::RIGHT_CENTER, kbd, theme::mono(12.5), p.secondary);
    r
}

fn projects_heading(ui: &mut Ui, p: &Palette) -> Option<Click> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.set_height(30.0);
        ui.add_space(8.0);
        ui.label(RichText::new("Projects").font(theme::font_medium(13.0)).color(p.secondary));
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            let add = view::icon_button(ui, "plus", 15.0, 24.0, p.muted, "Add projects");
            view::menu(&add, p).width(224.).align(egui::RectAlign::BOTTOM_END).show(|ui| {
                if view::menu_row(ui, "Add a project folder…", false, p.ink).clicked() {
                    action = Some(Click::AddFolder);
                    ui.close();
                }
                if view::menu_row(ui, "Scan for Git repositories…", false, p.ink).clicked() {
                    action = Some(Click::ScanRepos);
                    ui.close();
                }
            });
            if view::icon_button(ui, "search", 15., 24., p.muted, "Search projects").clicked() {
                action = Some(Click::SearchProjects);
            }
        });
    });
    action
}

fn project_filter(ui: &mut Ui, query: &mut String, p: &Palette) -> bool {
    let field = Frame::new()
        .fill(p.raised)
        .stroke(Stroke::new(1., p.muted))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(7, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.;
                ui.add(
                    egui::TextEdit::singleline(query)
                        .id(Id::unique("search"))
                        .hint_text(RichText::new("Search projects and threads").color(p.secondary))
                        .font(theme::font(13.))
                        .frame(Frame::new())
                        .desired_width(ui.available_width() - 26.),
                );
                view::icon_button(ui, "close", 14., 22., p.muted, "Clear and close search").clicked()
            })
            .inner
        });
    ui.add_space(5.);
    field.inner
}

/// A project's line (`.proj-head`): its folder and name; on hover, a new conversation and a menu.
fn project_head(ui: &mut Ui, g: &store::Project, folded: bool, here: bool, p: &Palette) -> Option<HeadClick> {
    let (rect, r) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 28.0), Sense::click());
    let menu_id = Id::unique(("proj-menu", &g.path));
    if !ui.is_rect_visible(rect) && !egui::Popup::is_id_open(ui.ctx(), menu_id) {
        return None;
    }
    let hot = r.hovered() || ui.rect_contains_pointer(rect) || egui::Popup::is_id_open(ui.ctx(), menu_id);
    if hot {
        ui.painter().rect_filled(rect, 8.0, p.hover);
    }
    let cy = rect.center().y;
    let icon = if folded || g.path.is_none() { "folder" } else { "folderOpen" };
    let mark = if hot || here { p.soft } else { p.muted };
    icons::paint(
        ui,
        Rect::from_center_size(egui::pos2(rect.left() + 12.5, cy), egui::vec2(15.0, 15.0)),
        icon,
        15.0,
        mark,
    );
    let color = if hot || here { p.ink } else { p.muted };
    let job = egui::text::LayoutJob {
        wrap: egui::text::TextWrapping::truncate_at_width(rect.width() - 90.0),
        ..egui::text::LayoutJob::single_section(
            g.name.clone(),
            egui::TextFormat::simple(theme::font_medium(13.0), color),
        )
    };
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    ui.painter().galley(egui::pos2(rect.left() + 25.0, cy - galley.size().y / 2.0), galley, color);
    let mut out = None;
    if hot && g.path.is_some() {
        let mut tools = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(Rect::from_min_max(egui::pos2(rect.right() - 54.0, rect.top() + 2.0), rect.right_bottom()))
                .layout(egui::Layout::right_to_left(Align::Center)),
        );
        tools.spacing_mut().item_spacing.x = 2.0;
        let more = view::icon_button(&mut tools, "more", 15.0, 24.0, p.muted, "");
        view::menu(&more, p).width(220.0).id(menu_id).show(|ui| {
            if view::menu_row(ui, "New conversation", false, p.ink).clicked() {
                out = Some(HeadClick::New);
                ui.close();
            }
            if view::menu_row(ui, "Show in Finder", false, p.ink).clicked() {
                out = Some(HeadClick::Reveal);
                ui.close();
            }
            if view::menu_row(ui, "Remove from the sidebar", false, p.ink).clicked() {
                out = Some(HeadClick::Remove);
                ui.close();
            }
        });
        if view::icon_button(&mut tools, "plus", 15.0, 24.0, p.muted, "New conversation here").clicked() {
            out = Some(HeadClick::New);
        }
    }
    if out.is_none() && r.clicked() {
        out = Some(HeadClick::Toggle);
    }
    if let Some(path) = &g.path {
        r.on_hover_text(path.display().to_string());
    }
    out
}

/// A conversation's line (`#sessions .row`): title and age; a dot while it works or when it finished unseen.
fn session_row(
    ui: &mut Ui,
    row: &store::Row,
    s: RowState,
    now: f64,
    p: &Palette,
    project: Option<&str>,
) -> Option<Click> {
    let height = if project.is_some() { 44. } else { 29. };
    let (_, rect) = ui.allocate_space(egui::vec2(ui.available_width(), height));
    // Keep keyboard focus on the same conversation when the working list reorders.
    let r = ui.interact(rect, Id::unique(("session-row", &row.dir)), Sense::click());
    let title = if row.title.is_empty() { "New conversation" } else { row.title.as_str() };
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, s.current, title));
    if r.gained_focus() {
        r.scroll_to_me(None);
    }
    // Keep drawing the anchor when the pointer moves onto the popup, even if the list reorders.
    let menu_id = Id::unique(("session-menu", &row.dir));
    if !ui.is_rect_visible(rect) && !r.has_focus() && !egui::Popup::is_id_open(ui.ctx(), menu_id) {
        return None;
    }
    let hot = r.hovered() || ui.rect_contains_pointer(rect) || egui::Popup::is_id_open(ui.ctx(), menu_id);
    if s.current {
        ui.painter().rect_filled(rect, 8.0, p.press);
    } else if hot {
        ui.painter().rect_filled(rect, 8.0, p.hover);
    }
    let cy = rect.top() + 14.5;
    if let Some(name) = project {
        let label = view::line(name, theme::secondary_font(), p.secondary, rect.width() - 35.);
        let galley = ui.fonts_mut(|f| f.layout_job(label));
        ui.painter().galley(rect.min + egui::vec2(24., 23.), galley, p.secondary);
    }
    let dot = egui::pos2(rect.left() + 12.5, cy);
    if s.busy {
        // the logo's colours flowing through the dot
        let (t, focused) = ui.input(|i| (i.time as f32, i.viewport().focused != Some(false)));
        let k = (t / 2.6).fract() * (theme::SPECTRUM.len() - 1) as f32;
        let (a, b) = (k.floor() as usize, (k.floor() as usize + 1).min(theme::SPECTRUM.len() - 1));
        let color = theme::SPECTRUM[a].lerp_to_gamma(theme::SPECTRUM[b], k.fract());
        ui.painter().circle_filled(dot, 4.5, color);
        if focused {
            ui.ctx().request_repaint_after(Duration::from_millis(120));
        }
    } else if s.unread {
        ui.painter().circle_filled(dot, 4.5, p.ok);
    } else if s.draft {
        icons::paint(ui, Rect::from_center_size(dot, egui::vec2(12.0, 12.0)), "pencil", 12.0, p.muted);
    }
    view::focus_ring(ui, &r, p);
    let (font, color) = if s.current { (theme::font_medium(13.5), p.ink) } else { (theme::font(13.5), p.soft) };
    let job = view::line(title, font, color, rect.width() - 24.0 - 44.0);
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    let clipped = galley.elided;
    ui.painter().galley(egui::pos2(rect.left() + 24.0, cy - galley.size().y / 2.0), galley, color);
    let mut out = None;
    if hot {
        let more_rect = Rect::from_center_size(egui::pos2(rect.right() - 15.0, cy), egui::vec2(24.0, 24.0));
        let mut tools = ui.new_child(egui::UiBuilder::new().max_rect(more_rect));
        let more = view::icon_button(&mut tools, "more", 15.0, 24.0, p.muted, "");
        view::menu(&more, p).id(menu_id).width(SESSION_MENU_WIDTH).show(|ui| {
            if let Some(item) = session_menu(ui, row.pinned, false) {
                out = Some(Click::Menu(row.dir.clone(), row.title.clone(), item));
            }
        });
    } else {
        let age = store::age(now, row.asked);
        ui.painter().text(
            egui::pos2(rect.right() - 8.0, cy),
            egui::Align2::RIGHT_CENTER,
            age,
            theme::secondary_font(),
            p.secondary,
        );
    }
    if out.is_none() && r.clicked() {
        out = Some(Click::Open(row.dir.clone()));
    }
    if clipped && ui.is_rect_visible(rect) && !egui::Popup::is_any_open(ui.ctx()) {
        let tip = if r.has_focus() { egui::Tooltip::for_widget(&r) } else { egui::Tooltip::for_enabled(&r) };
        tip.show(|ui| {
            ui.set_max_width(ui.spacing().tooltip_width);
            ui.add(egui::Label::new(title).wrap());
        });
    }
    out
}

/// "No sessions yet", "Show all 80" (`.proj .none`, `.proj .all`).
fn note_row(ui: &mut Ui, text: &str, p: &Palette) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 23.0), Sense::click());
    let color = if r.hovered() && text.starts_with("Show") { p.ink } else { p.secondary };
    ui.painter().text(
        rect.left_center() + egui::vec2(24.0, 0.0),
        egui::Align2::LEFT_CENTER,
        text,
        theme::secondary_font(),
        color,
    );
    r
}

fn hairline(ui: &mut Ui, p: &Palette) {
    ui.add_space(4.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0, p.hair));
    ui.add_space(4.0);
}

/// A path with the home folder as "~" (app.js `short`).
fn short_path(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && path.starts_with(&home) => format!("~{}", &path[home.len()..]),
        _ => path.to_string(),
    }
}

// A maximum alone lets egui cap a scroll area at the modal's *previous* height, even after a resize.
fn overlay_scroll(room: f32) -> ScrollArea {
    ScrollArea::vertical().min_scrolled_height(room).max_height(room).auto_shrink([false, true])
}

/// A dialog's title (`dialog h2`).
fn title(ui: &mut Ui, text: &str, p: &Palette) {
    ui.label(RichText::new(text).font(theme::font_semibold(15.5)).color(p.ink));
    ui.add_space(6.0);
}

/// A dialog's text (`dialog p`).
fn body(ui: &mut Ui, text: &str, p: &Palette) {
    ui.add(egui::Label::new(RichText::new(text).font(theme::font(13.0)).color(p.muted)).wrap());
}

/// Buttons on the right of a dialog (`dialog .row`), first the one that does it. A row of its own height: a
/// right-to-left layout alone takes all the height left, and a modal grows to the screen's.
fn button_row(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let size = egui::vec2(ui.available_width(), 32.0);
    ui.allocate_ui_with_layout(size, egui::Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        add(ui)
    });
}

/// A choice of a dialog (`dialog .choices button`): a card as wide as the dialog, its label and a line under it.
fn choice(ui: &mut Ui, label: &str, detail: &str, p: &Palette) -> bool {
    let r = Frame::new()
        .stroke(Stroke::new(1.0, p.hair))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(label).font(theme::font_medium(13.5)).color(p.ink));
            ui.label(RichText::new(detail).font(theme::font(12.5)).color(p.muted));
        })
        .response
        .interact(Sense::click());
    if r.hovered() {
        ui.painter().rect_filled(r.rect, 10.0, p.hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    r.clicked()
}

/// A button (`.btn`; `.btn.ink` for the one that does it); true when clicked.
fn button(ui: &mut Ui, text: &str, primary: bool, p: &Palette) -> bool {
    let (fill, color, stroke) = if primary { (p.ink, p.bg, p.ink) } else { (p.raised, p.ink, p.hair) };
    let b = egui::Button::new(RichText::new(text).font(theme::font_medium(13.0)).color(color))
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(CornerRadius::same(8))
        .min_size(egui::vec2(0.0, 30.0));
    let r = ui.add(b);
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    r.clicked()
}

fn group_label(ui: &mut Ui, text: &str, p: &Palette) {
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.add_space(4.0);
        ui.label(RichText::new(text).font(theme::font_medium(11.5)).color(p.faint));
    });
    ui.add_space(6.0);
}

fn group(ui: &mut Ui, p: &Palette, add: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(p.bg)
        .stroke(Stroke::new(1.0, p.hair))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(0, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            add(ui);
        });
}

fn toggle_changed(ui: &mut Ui, label: &str, detail: &str, on: bool, p: &Palette) -> bool {
    let mut value = if on { "on" } else { "off" }.to_string();
    detail_row(ui, label, detail, p, |ui| {
        segmented(ui, &mut value, &[("off", "Off"), ("on", "On")], p);
    });
    (value == "on") != on
}

fn setting_row(ui: &mut Ui, label: &str, p: &Palette, control: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.set_min_height(36.0);
        ui.add_space(14.0);
        ui.label(RichText::new(label).font(theme::font(13.5)).color(p.ink));
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            ui.add_space(14.0);
            control(ui);
        });
    });
}

/// A setting with a line under its name (`.setting` with `small`), its control on the right.
fn detail_row(ui: &mut Ui, label: &str, detail: &str, p: &Palette, control: impl FnOnce(&mut Ui)) {
    let size = egui::vec2(ui.available_width(), 54.0);
    ui.allocate_ui_with_layout(size, egui::Layout::right_to_left(Align::Center), |ui| {
        ui.add_space(14.0);
        ui.spacing_mut().item_spacing.x = 8.0;
        control(ui);
        // Reserve the controls first: a long account name must not push them out of the dialog.
        let labels = egui::vec2((ui.available_width() - 14.0).max(0.0), 34.0);
        ui.allocate_ui_with_layout(labels, egui::Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.add(egui::Label::new(RichText::new(label).font(theme::font(13.5)).color(p.ink)).truncate());
            ui.add(egui::Label::new(RichText::new(detail).font(theme::font(12.0)).color(p.muted)).truncate());
        });
    });
}

/// The line under the ChatGPT row: the account signed in (`freehand status`'s name for it), or what signing in gives.
fn chatgpt_detail(account: Option<serde_json::Map<String, serde_json::Value>>) -> String {
    let Some(a) = account else { return "Use your ChatGPT plan".into() };
    let who = a.get("email").and_then(|v| v.as_str()).or_else(|| a.get("subject").and_then(|v| v.as_str()));
    format!("Signed in as {}", who.unwrap_or("your ChatGPT account"))
}

/// A setting's choices, as the models panel's effort: the value chosen, written back.
fn segmented(ui: &mut Ui, value: &mut String, choices: &[(&str, &str)], p: &Palette) {
    let owned: Vec<(&str, String)> = choices.iter().map(|(v, t)| (*v, t.to_string())).collect();
    ui.allocate_ui(egui::vec2(210.0, 28.0), |ui| {
        if let Some(v) = view::segmented(ui, value, &owned, p) {
            *value = v.to_string();
        }
    });
}

/// Where the window is dragged by, as the page's `-webkit-app-region: drag`; a double click zooms it.
fn drag_area(ui: &mut Ui, rect: Rect) {
    let r = ui.interact(rect, ui.scope_id().with("drag"), Sense::click_and_drag());
    if r.drag_started() {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
    if r.double_clicked() {
        let max = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!max));
    }
}

fn flag_of(dir: &Path, key: &str) -> bool {
    util::read_json(&dir.join("session.json")).ok().and_then(|v| v.get(key).and_then(|x| x.as_bool())).unwrap_or(false)
}

/// Pin a session to the top of its project, or archive it out of the list, in its session.json (as server.py's
/// `flag`: archiving takes the pin off).
fn set_flag(dir: &Path, key: &str, on: bool) -> Result<(), String> {
    let _metadata = util::FileLock::directory(dir).map_err(|e| e.to_string())?;
    let path = dir.join("session.json");
    let mut data = util::read_json(&path).map_err(|e| e.to_string())?;
    let Some(map) = data.as_object_mut() else { return Err("session.json is not an object".into()) };
    if on {
        map.insert(key.into(), json!(true));
    } else {
        map.remove(key);
    }
    if key == "archived" && on {
        map.remove("pinned");
    }
    util::write_json(&path, &data).map(|_| ()).map_err(|e| e.to_string())
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.poll();
        let ctx = ui.ctx().clone();
        let p = theme::pal(ui);
        let room = ui.available_width() - if self.sidebar { SIDEBAR } else { 0. };
        let modal = self.dialog.is_some() || media::showing(&ctx) || self.drawer.overlay(room);
        // Check before drawing the sidebar: its popup closes on Escape, but the chat must not stop too.
        let popup = egui::Popup::is_any_open(&ctx);
        if !modal {
            let o = &mut self.open[self.current];
            media::input(&ctx, &mut o.draft, &mut o.imports, self.notify.clone());
        }
        // Escape belongs to the filter before it belongs to the conversation, even after the field lost focus.
        if self.sidebar && self.search.is_some() && !modal && !popup && view::stop_shortcut(&ctx) {
            self.search = None;
        }
        self.questions(&ctx, modal || popup);
        if !modal && self.chat().busy() && view::stop_shortcut(&ctx) {
            if let Err(e) = self.chat().try_stop() {
                self.say(e, true);
            }
        }
        if !modal && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::N)) {
            let here = self.here();
            self.new_conversation(here.as_deref(), &ctx);
        }
        if !modal && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::K)) {
            self.dialog = Some(Dialog::Search(Default::default()));
        }
        if self.sidebar {
            let top = if MAC { 46 } else { 16 };
            egui::Panel::left("sidebar")
                .resizable(false)
                .exact_size(SIDEBAR)
                .frame(Frame::new().fill(p.side).inner_margin(Margin { left: 12, right: 12, top, bottom: 12 }))
                .show(ui, |ui| self.sidebar(ui, &p));
        }
        let mut actions = vec![];
        let provider = self.model_source();
        self.models_for(&provider, false);
        let fresh = self.chat().dir.is_none() && self.chat().conv.entries.is_empty() && !self.chat().busy();
        egui::Panel::top("header")
            .exact_size(62.0)
            .show_separator_line(false)
            .frame(Frame::new().fill(p.bg).inner_margin(Margin::symmetric(24, 10)))
            .show(ui, |ui| self.header(ui, &p));
        self.drawer.show(ui, &mut self.open[self.current], self.notify.clone(), &p);
        if fresh {
            let models = self.models.remove(&provider).unwrap_or_default();
            egui::CentralPanel::default().frame(Frame::new().fill(p.bg)).show(ui, |ui| {
                self.welcome(ui, &provider, &models, &mut actions, &p);
            });
            self.models.insert(provider, models);
        } else {
            let empty_models = ModelList::default();
            egui::Panel::bottom("composer")
                .show_separator_line(false)
                .frame(Frame::new().fill(p.bg).inner_margin(Margin { left: 32, right: 32, top: 4, bottom: 18 }))
                .show(ui, |ui| {
                    view::column(ui, 0.0, |ui| {
                        let o = &mut self.open[self.current];
                        let models = self.models.get(&provider).unwrap_or(&empty_models);
                        view::questions(ui, &mut o.chat, &mut actions);
                        let prefs = self.model_preferences.picker(&provider, &o.chat.cfg);
                        view::composer(ui, &o.chat, &mut o.draft, o.imports.busy(), models, prefs, &mut actions);
                    });
                });
            let thinking = self.settings.thinking.clone();
            let now = util::now();
            egui::CentralPanel::default().frame(Frame::new().fill(p.bg)).show(ui, |ui| {
                let shown = view::Shown { chat: &self.open[self.current].chat, thinking: &thinking, now };
                view::conversation(ui, shown, &mut self.md, &mut actions);
            });
            if self.chat().busy() {
                ctx.request_repaint_after(Duration::from_millis(500)); // the "Working · 12s" clock
            }
        }
        self.act(actions, &ctx);
        self.dialogs(ui, &p);
        media::modal(&ctx);
        if let Some(t) = &self.toast {
            let now = util::now();
            if now > t.until {
                self.toast = None;
            } else {
                let (text, error, left) = (t.text.clone(), t.error, (t.until - now).clamp(0.05, 8.0));
                egui::Area::new(Id::unique("toast")).anchor(egui::Align2::CENTER_TOP, [0.0, 16.0]).show(&ctx, |ui| {
                    view::popup_frame(&p).inner_margin(Margin::symmetric(14, 10)).show(ui, |ui| {
                        ui.set_max_width(520.0);
                        let color = if error { p.red } else { p.ink };
                        ui.add(egui::Label::new(RichText::new(text).font(theme::font(13.0)).color(color)).wrap());
                    });
                });
                ctx.request_repaint_after(Duration::from_secs_f64(left));
            }
        }
        let focused = ctx.input(|i| i.viewport().focused != Some(false));
        if focused && !self.was_focused && util::now() - self.refreshed > 5.0 {
            self.start_bg_refresh();
        }
        if focused && !self.was_focused {
            self.model_preferences.refresh_if_changed();
        }
        self.was_focused = focused;
        // Pick up turns from other Freehand processes even without local mouse or keyboard input.
        ctx.request_repaint_after(Duration::from_secs(if focused { 5 } else { 30 }));
    }
}

/// The folder a terminal started `freehand app` in, unless it is no project (/ or the home folder).
fn usable_start(dir: &Path) -> bool {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    dir.is_dir() && dir != Path::new("/") && Some(dir.to_path_buf()) != home
}

/// Show a file or folder in the system's file manager.
fn reveal(path: &Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
    #[cfg(not(target_os = "macos"))]
    let _ = std::process::Command::new("xdg-open")
        .arg(if path.is_dir() { path } else { path.parent().unwrap_or(path) })
        .spawn();
}

/// The ChatGPT row's one button: its label, the `freehand` command it runs, and the name of that work.
fn chatgpt_action(signed_in: bool) -> (&'static str, &'static [&'static str], &'static str) {
    if signed_in {
        ("Sign out", &["logout"], "Sign-out")
    } else {
        ("Sign in", &["login"], "ChatGPT sign-in")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The height *add* takes in a 800×600 screen with nothing else in it.
    fn height_of(add: impl Fn(&mut Ui)) -> f32 {
        let ctx = egui::Context::default();
        let mut height = 0.0;
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let input = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
        let mut out = ctx.run_ui(input, |ui| height = ui.scope(|ui| add(ui)).response.rect.height());
        out.textures_delta.clear(); // no renderer takes the font texture here
        height
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn dock_keeps_the_bundled_icon_when_the_window_opens() {
        assert_eq!(viewport().icon.as_deref(), Some(&egui::IconData::default()));
    }

    #[test]
    fn a_row_of_buttons_is_as_tall_as_its_buttons() {
        let p = theme::palette(true);
        let h = height_of(|ui| {
            button_row(ui, |ui| {
                button(ui, "OK", true, &p);
            });
        });
        assert!(h < 40.0, "the row took {h} points");
    }

    #[test]
    fn the_key_list_shows_the_common_services_those_with_a_key_and_the_one_being_added() {
        let names =
            |list: Vec<usize>| list.into_iter().map(|i| keyed_services().nth(i).unwrap().0.name).collect::<Vec<_>>();
        let common = ["openai", "anthropic", "openrouter", "gemini", "deepseek"];
        assert_eq!(names(listed_services(None, |_| false)), common);
        let groq = keyed_services().position(|(s, _)| s.name == "groq").unwrap();
        let xai = keyed_services().position(|(s, _)| s.name == "xai").unwrap();
        let shown = names(listed_services(Some(groq), |i| i == xai));
        assert_eq!(shown, [&common[..], &["xai", "groq"]].concat());
    }

    #[test]
    fn a_key_is_saved_from_the_environment_or_missing() {
        let saved: HashSet<String> = ["ANTHROPIC_API_KEY".to_string()].into();
        let env = |name: &str| name == "OPENAI_API_KEY";
        assert_eq!(key_state("ANTHROPIC_API_KEY", &saved, env), KeyState::Saved);
        assert_eq!(key_state("OPENAI_API_KEY", &saved, env), KeyState::Environment);
        assert_eq!(key_state("GROQ_API_KEY", &saved, env), KeyState::Missing);
    }

    #[test]
    fn the_chatgpt_row_names_the_account_by_its_email_or_else_its_subject() {
        let acct = |v: serde_json::Value| v.as_object().cloned();
        assert_eq!(chatgpt_detail(acct(json!({"email": "a@b.c", "subject": "s"}))), "Signed in as a@b.c");
        assert_eq!(chatgpt_detail(acct(json!({"email": null, "subject": "user-1"}))), "Signed in as user-1");
        assert_eq!(chatgpt_detail(None), "Use your ChatGPT plan");
    }

    #[test]
    fn the_chatgpt_row_offers_sign_out_when_signed_in_and_sign_in_when_not() {
        assert_eq!(chatgpt_action(true), ("Sign out", &["logout"][..], "Sign-out"));
        assert_eq!(chatgpt_action(false), ("Sign in", &["login"][..], "ChatGPT sign-in"));
    }
}
