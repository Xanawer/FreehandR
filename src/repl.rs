//! The interactive session: the input box of `tui`, the conversation printed as it streams, Ctrl-C or Esc to stop a
//! turn, and the slash commands. In a terminal it runs on one fixed full screen, as the Python Freehand's does: the
//! conversation in a log above the input, which stays live while the model works (`Live`). It shares session
//! files across the command line, terminal and window.

mod clipboard;
mod follow;
mod mcp;
mod models;
mod recovery;
mod sessions;
mod setup;

use crate::cli::{watch_interrupts, Cli};
use crate::inputs::{image_limit, store_image, Message};
use crate::meter;
use crate::questions;
use crate::render::{self, Renderer};
use crate::runtime::agent::{Agent, Shared, TurnError};
use crate::session;
use crate::snapshots::{Checkpoint, Snapshots};
use crate::tui;
use serde_json::{json, Map, Value};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub const HELP: &[(&str, &str)] = &[
    ("/diff", "file changes since your last message (/diff all: since the first; /diff PATH: one file)"),
    ("/undo", "put the files back as they were before your last message"),
    ("/copy", "copy the model's last reply (/copy 2: the one before it; /copy code: a code block in it)"),
    ("/fork", "copy this conversation into a new session and go on there (also /branch)"),
    ("/context", "open the model's editable transcript in $EDITOR"),
    ("/thinking", "show the model's reasoning summaries (full) or leave them out"),
    ("/export", "save this session as a web page (or Markdown: /export notes.md)"),
    ("/new", "start a new session in this directory"),
    ("/resume", "switch to an earlier session (ctrl+a: every folder's; ctrl+r renames, ctrl+d deletes)"),
    ("/rename", "give this session a title"),
    ("/titles", "choose automatic titles for new chats (auto, codex, off)"),
    ("/status", "model, credentials, context and cost of this session"),
    ("/quit", "leave (Ctrl-D also works)"),
    ("/model", "switch the model"),
    ("/effort", "reasoning effort, among those the model takes"),
    ("/usage", "this session's tokens and cost (and your ChatGPT plan's page)"),
    ("/login", "sign in with ChatGPT, Codex, Claude or Copilot, or save an API key"),
    ("/logout", "remove a sign-in or a saved API key"),
    ("/mcp", "your MCP servers and their tools"),
    ("/add-dir", "add a folder whose files @ completes in this project"),
    ("/remove-dir", "take an added folder off @ completion"),
    ("/skills", "the skills a new session here is told about"),
    ("/theme", "dark or light colours, or auto (the terminal's)"),
    ("/vim", "vim keys in the input, or back to the usual ones"),
    ("/mouse", "turn mouse capture off (the terminal selects) or back on (wheel scrolls, drag copies)"),
    ("/help", "commands and keys"),
];

/// The first time in a folder: whether the person trusts what is in it. None when they backed out.
fn ask_trust(cwd: &Path) -> Option<bool> {
    eprintln!("Do you trust the files in this folder?\n  {}", session::project_key(cwd));
    eprintln!(
        "Either way, commands run with your permissions: FreehandR has no sandbox. Use a container for code you do \
not trust."
    );
    eprintln!("  y  Yes, I trust this folder (its AGENTS.md and project skills are loaded)");
    eprintln!("  n  No (its AGENTS.md and project skills are left out)");
    let mut ed = rustyline::DefaultEditor::new().ok()?;
    loop {
        match ed.readline("trust? [y/n] ") {
            Ok(a) if a.trim().eq_ignore_ascii_case("y") => break set(cwd, true),
            Ok(a) if a.trim().eq_ignore_ascii_case("n") => break set(cwd, false),
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
}

fn set(cwd: &Path, trusted: bool) -> Option<bool> {
    if let Err(e) = session::set_trust(cwd, trusted) {
        eprintln!("{e}");
    }
    Some(trusted)
}

fn session_row(s: &session::Info) -> String {
    let cost = s.meta.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
    let cost = if cost >= 0.01 { format!(" · ${cost:.2}") } else { String::new() };
    let title = if s.title.is_empty() { "(no title)" } else { &s.title };
    let title = render::clean(title);
    format!("{title}  ({}, {} call{}{cost})", s.id(), s.turns, if s.turns != 1 { "s" } else { "" })
}

/// The session *wanted* names, the newest in *cwd* (*latest*), or one chosen from a list asked in the terminal: on
/// the full screen (*full*) the question leaves it for a moment. What went wrong goes to *say*.
fn pick_session(
    cwd: &Path,
    wanted: Option<&str>,
    latest: bool,
    full: bool,
    say: &mut dyn FnMut(&str),
) -> Option<PathBuf> {
    if let Some(w) = wanted.filter(|w| !w.is_empty()) {
        let found = session::find(w);
        if found.is_none() {
            say(&format!("No single session matches '{w}'."));
        }
        return found;
    }
    let found = session::for_cwd(cwd, true);
    if found.is_empty() {
        say("No earlier session in this directory; starting a new one.");
        return None;
    }
    if latest {
        return Some(found[0].path.clone());
    }
    let ask = || {
        for (i, s) in found.iter().take(20).enumerate() {
            eprintln!("{:>3}  {}", i + 1, session_row(s));
        }
        let mut ed = rustyline::DefaultEditor::new().ok()?;
        let answer = ed.readline("Resume which session? (number, Enter starts a new one) ").ok()?;
        let n: usize = answer.trim().parse().ok()?;
        found.get(n.checked_sub(1)?).map(|s| s.path.clone())
    };
    if full {
        tui::suspended(ask)
    } else {
        ask()
    }
}

pub fn run_interactive(cwd: &Path, args: &Cli, overrides: Map<String, Value>) -> i32 {
    if !std::io::stdin().is_terminal() {
        eprintln!("The interactive session needs a terminal; use `freehand -p \"<task>\"` for scripts.");
        return 2;
    }
    let mut d = if args.cont || args.resume.is_some() {
        pick_session(cwd, args.resume.as_deref(), args.cont, false, &mut |m| eprintln!("{m}"))
    } else {
        None
    };
    let resumed = d.is_some();
    if let (Some(old), true) = (&d, args.fork) {
        match session::fork(old) {
            Ok(new) => {
                eprintln!(
                    "Forked {} into {}.",
                    old.file_name().unwrap().to_string_lossy(),
                    new.file_name().unwrap().to_string_lossy()
                );
                d = Some(new);
            }
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
    }
    let d = match d {
        Some(d) => d,
        None => {
            if let Some(problem) = crate::cli::new_effort_problem(cwd, &overrides) {
                eprintln!("{problem}");
                return 2;
            }
            if session::trust(cwd).is_none() {
                // Nothing runs until this is answered, so a Herdr pane shows a question rather than a blank screen.
                crate::herdr::blocked("question", "Trust the files in this folder?");
                let trusted = ask_trust(cwd);
                crate::herdr::idle();
                if trusted.is_none() {
                    return 0;
                }
            }
            match session::create(Some(cwd), true, &overrides, true) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("Cannot create a session: {e}");
                    return 2;
                }
            }
        }
    };
    let mut app = match Repl::open(&d, cwd) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    if resumed {
        if let Some(problem) = crate::cli::resume_overrides(&mut app.agent.cfg, &overrides) {
            eprintln!("{problem}");
            return 2;
        }
    }
    app.overrides = overrides;
    if app.overrides.get("reasoning_effort").is_some_and(|e| e == crate::modelmetadata::PERSISTENT) {
        app.overrides.shift_remove("reasoning_effort");
    }
    app.run(args.first.clone())
}

pub struct Repl {
    pub dir: PathBuf,
    pub cwd: PathBuf,
    pub agent: Agent,
    pub snapshots: Snapshots,
    snap_warned: bool,
    titling: crate::background::Titling,
    hidden_steps: usize,
    seen: follow::Seen,
    overrides: Map<String, Value>,
    renderer: Arc<Mutex<Renderer>>,
    /// The next message is the session's first: it carries the context block.
    fresh: bool,
    /// The models the picker offers, fetched once.
    models: Option<(String, Vec<String>)>,
    window_refresh: Option<models::WindowRefresh>,
    /// On the full screen: the log the renderer writes to.
    log: Option<Arc<tui::ScreenLog>>,
    /// Messages typed while the model works (Python's `Session.queued`).
    queued: Arc<Mutex<Queue>>,
    /// The context-edit stage, which the screen plays.
    stage: Arc<Staging>,
    /// The model's questions in this session.
    questions: Asked,
}

/// Where an answer that the model did not wait for goes: the screen sends it as the person's next message.
#[derive(Default)]
struct Outbox(Mutex<Vec<String>>);

impl questions::Host for Outbox {
    /// The screen looks at the questions each time it draws.
    fn changed(&self) {}

    fn send(&self, text: &str) -> Result<(), String> {
        self.0.lock().unwrap().push(text.into());
        Ok(())
    }
}

type Asked = Arc<questions::Questions<Outbox>>;

/// Messages typed while the model works, under one lock with whether a turn takes them (Python's `Session.queued`
/// and `queue_lock`).
#[derive(Default)]
struct Queue {
    /// Oldest first, until the model gets them.
    messages: Vec<Message>,
    /// A turn runs and takes messages; false once it has given back what it did not deliver.
    open: bool,
}

/// The context-edit stage (Python's `Session.held`, `context_edited`, `release` and `wait_stage`), shared by the
/// thread that sees an edit and the screen that plays it: while the slam plays, what the renderer would print waits,
/// so that the edit's line comes first in the log once the stage closes.
#[derive(Default)]
struct Stage {
    /// The slam playing; None when the stage is down.
    slam: Option<Arc<meter::Slam>>,
    /// What waits for the stage to close, the edit first.
    held: Vec<(String, Value)>,
    /// The context window of the session's model while the full screen is up; no stage plays without it.
    window: Option<f64>,
    /// The share of the window after the last edit, for the footer while the turn runs.
    estimate: Option<f64>,
    usage: Option<Map<String, Value>>,
}

/// The stage, and the signal that it closed.
#[derive(Default)]
struct Staging {
    stage: Mutex<Stage>,
    closed: Condvar,
}

impl Staging {
    /// The stage, also after a panic while it was held (it holds nothing a half-done change can break): the screen's
    /// next frame and the next turn go on.
    fn lock(&self) -> MutexGuard<'_, Stage> {
        self.stage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// An event on its way to the renderer: false when it goes on, true when the stage takes it. An edit big enough
    /// to see starts a slam when none plays (Python's `Session.observe` and `context_edited`): from the share of the
    /// window before it to the estimate after, which the footer shows until the turn ends. A second edit while one
    /// plays only moves the bar, and everything waits behind the stage.
    fn hold(&self, kind: &str, data: &Value) -> bool {
        let mut st = self.lock();
        if kind == "usage" {
            st.usage = data.as_object().cloned();
            st.estimate = None;
            return true;
        }
        if matches!(kind, "tool_start" | "transcript_edit") {
            let key = if kind == "tool_start" { "tool_calls" } else { "transcript_edits" };
            if let Some(meta) = &mut st.usage {
                let count = meta.get(key).and_then(Value::as_u64).unwrap_or(0);
                meta.insert(key.into(), json!(count + 1));
            }
        }
        if kind == "transcript_edit" {
            let num = |k: &str| data.get(k).and_then(Value::as_f64);
            let (before, after) = match (st.window, num("tokens_before").filter(|t| *t != 0.0), num("tokens_after_est"))
            {
                (Some(w), Some(t0), Some(t1)) => ((t0 / w).min(1.0), (t1 / w).min(1.0)),
                _ => return st.slam.is_some() && st.held(kind, data),
            };
            st.estimate = Some(after);
            let viewed = data.get("viewed").is_some_and(|v| crate::util::truthy(Some(v)));
            if st.slam.is_none() && !viewed && (after - before).abs() > 0.005 {
                let by_model = data.get("when").and_then(Value::as_str) != Some("between turns");
                let note = render::edit_note(data);
                st.slam = Some(Arc::new(meter::Slam::new(before, after, &note, None, by_model)));
                return st.held(kind, data);
            }
        }
        st.slam.is_some() && st.held(kind, data)
    }

    /// The stage has closed, or is cut short: the renderer gets what was held, in order, before anything new.
    fn release(&self, st: &mut Stage, renderer: &Mutex<Renderer>) {
        st.slam = None;
        let held = std::mem::take(&mut st.held);
        // a turn's end may go on: it needs the stage, which is still taken, so its lines come after these; and a
        // bug in printing them leaves it nothing to wait for
        self.closed.notify_all();
        let mut r = renderer.lock().unwrap_or_else(PoisonError::into_inner);
        // a bug in printing one event still lets the rest through (a `tool_end` among them ends the running
        // command's activity line); the first panic goes on after them, to be reported where it would have been
        let mut failed = None;
        for (kind, data) in held {
            if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.observe(&kind, &data))) {
                failed.get_or_insert(e);
            }
        }
        drop(r);
        if let Some(e) = failed {
            std::panic::resume_unwind(e);
        }
    }

    /// Release what was held once the slam has played (the screen's tick); true while it still plays.
    fn tick(&self, renderer: &Mutex<Renderer>) -> bool {
        let mut st = self.lock();
        match &st.slam {
            Some(slam) if slam.done(None) => self.release(&mut st, renderer),
            Some(_) => return true,
            None => {}
        }
        false
    }

    /// Before a turn's last lines: let the stage close, or cut it short (*cut*), so its line comes first (Python's
    /// `Session.wait_stage`).
    fn wait(&self, renderer: &Mutex<Renderer>, cut: bool) {
        let st = self.lock();
        let most = Duration::from_secs_f64(meter::TOTAL / meter::FPS + 1.0);
        let (mut st, _) = self
            .closed
            .wait_timeout_while(st, if cut { Duration::ZERO } else { most }, |st| st.slam.is_some())
            .unwrap_or_else(PoisonError::into_inner);
        if st.slam.is_some() {
            self.release(&mut st, renderer);
        }
    }
}

/// After a turn ended in a bug: the stage cut short, so its line and what it held come first, as when a turn fails
/// (Python's `wait_stage(cut=True)`); then what went wrong and where (*panics*), kept off the full screen (there it
/// would be drawn over), and the turn closed in the log.
fn stopped_unexpectedly(renderer: &Mutex<Renderer>, stage: &Staging, panics: Vec<String>) {
    renderer.clear_poison();
    stage.wait(renderer, true);
    let mut r = renderer.lock().unwrap_or_else(PoisonError::into_inner);
    for message in panics {
        r.error(&message);
    }
    r.close_turn(vec![crate::rich::seg("the turn stopped unexpectedly", "err")]);
}

/// The stage's tick on the screen thread: true while the slam plays. What the stage held was printed on the worker
/// before there was a stage, where a bug ends the turn (`Repl::recover`); here one is reported in the log (with
/// *panics*, where it happened) and the screen goes on.
fn tick_stage(stage: &Staging, renderer: &Mutex<Renderer>, panics: impl FnOnce() -> Vec<String>) -> bool {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| stage.tick(renderer))) {
        Ok(playing) => playing,
        Err(_) => {
            renderer.clear_poison();
            let mut r = renderer.lock().unwrap();
            for message in panics() {
                r.error(&message);
            }
            false
        }
    }
}

impl Stage {
    /// The stage takes an event: it is printed once the stage closes.
    fn held(&mut self, kind: &str, data: &Value) -> bool {
        self.held.push((kind.to_string(), data.clone()));
        true
    }
}

impl Queue {
    /// The model has *text* now, so it leaves the queue. A `!command`'s output reaches the model the same way and
    /// takes nothing from it (Python's `Session.observe` drops the oldest message, whatever was delivered).
    fn delivered(&mut self, text: &str) -> Option<String> {
        let i = self.messages.iter().position(|m| m.text == text)?;
        Some(self.messages.remove(i).visible)
    }

    fn pending(&mut self, agent: &Agent) -> Vec<Message> {
        let messages = agent
            .shared
            .take_pending()
            .into_iter()
            .map(|(text, _)| {
                let visible = self.delivered(&text).unwrap_or_else(|| text.clone());
                Message { text, visible, ..Default::default() }
            })
            .collect();
        self.messages.clear();
        messages
    }

    fn sync_visible(&self, out: &mut Vec<String>) {
        if self.messages.is_empty() && out.is_empty() {
            return;
        }
        out.clear();
        out.extend(self.messages.iter().map(|m| m.visible.clone()));
    }

    #[cfg(test)]
    fn visible(&self) -> Vec<String> {
        self.messages.iter().map(|m| m.visible.clone()).collect()
    }
}

#[derive(Debug, PartialEq)]
enum Alert {
    Bell,
    System(String),
}

fn turn_alert(elapsed: f64, status: &str, mode: Option<&str>, mac: bool) -> Option<Alert> {
    if elapsed < 30.0 || mode == Some("off") {
        None
    } else if mac && mode == Some("system") {
        let message = match status {
            "replied" | "done" => "Turn finished".into(),
            _ => format!("Turn ended: {status}"),
        };
        Some(Alert::System(message))
    } else {
        Some(Alert::Bell)
    }
}

fn notify(elapsed: f64, status: &str) {
    let settings = session::load_settings();
    let mode = settings.get("notify").and_then(Value::as_str);
    match turn_alert(elapsed, status, mode, cfg!(target_os = "macos")) {
        Some(Alert::Bell) => {
            // Ring once, outside the log. Redraws and the scrollback copy must not repeat it.
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(b"\x07");
            let _ = out.flush();
        }
        Some(Alert::System(message)) => {
            // Pass the status as data, and give the helper no access to the interactive terminal.
            let script = "on run argv\ndisplay notification (item 1 of argv) with title \"FreehandR\"\nend run";
            let mut cmd = Command::new("osascript");
            cmd.args(["-e", script, &message]);
            let _ = crate::process::capture(&mut cmd, &[], Duration::from_secs(5), 0);
        }
        None => {}
    }
}

impl Repl {
    pub fn open(dir: &Path, cwd: &Path) -> Result<Repl, String> {
        let mut log = Renderer::stdout();
        // the interactive session: reasoning stays out of the log unless /thinking full is set
        log.live = true;
        log.thinking = thinking_setting();
        Repl::open_with(dir, cwd, Arc::new(Mutex::new(log)), Arc::default(), Arc::default())
    }

    /// Open the session in *dir*, printing with *renderer* (the one already on screen when switching sessions).
    fn open_with(
        dir: &Path,
        cwd: &Path,
        renderer: Arc<Mutex<Renderer>>,
        queued: Arc<Mutex<Queue>>,
        stage: Arc<Staging>,
    ) -> Result<Repl, String> {
        let mut agent = Agent::new(dir).map_err(|e| e.to_string())?;
        agent.log_to_stderr = false;
        agent.steerable = true;
        agent.login_hint = "`freehand login` (in another terminal)".into();
        agent.start()?;
        crate::hooks::attach(&mut agent, cwd);
        let (r2, q2, s2) = (renderer.clone(), queued.clone(), stage.clone());
        agent.observer = Some(Box::new(move |k, v| {
            let mut delivery;
            let mut data = v;
            if k == "delivered" {
                let text = v.get("text").and_then(Value::as_str).unwrap_or("");
                if let Some(visible) = q2.lock().unwrap().delivered(text) {
                    delivery = v.clone();
                    delivery["text"] = json!(visible);
                    data = &delivery;
                }
            }
            if !s2.hold(k, data) {
                r2.lock().unwrap().observe(k, data)
            }
        }));
        let fresh = agent.items.is_empty();
        let (dir, cwd) = (dir.to_path_buf(), cwd.to_path_buf());
        let work =
            agent.cfg.get("workdir").and_then(Value::as_str).filter(|p| !p.is_empty()).map(Path::new).unwrap_or(&cwd);
        let snapshots = Snapshots::new(&dir, work);
        Ok(Repl {
            dir,
            cwd,
            agent,
            renderer,
            fresh,
            models: None,
            window_refresh: None,
            log: None,
            queued,
            stage,
            snapshots,
            snap_warned: false,
            titling: Default::default(),
            hidden_steps: 0,
            seen: Default::default(),
            overrides: Map::new(),
            questions: Arc::new(questions::Questions::new(Outbox::default())),
        })
    }

    /// Only the full screen can collect answers, so only there may the model ask.
    fn on_screen(&mut self, log: Arc<tui::ScreenLog>) {
        self.log = Some(log);
        self.agent.set_user_input(self.questions.clone());
        if self.fresh && self.trusted() {
            Snapshots::warm(&self.workdir());
        }
    }

    /// What the status-line command gets: what the session already knows about itself.
    fn facts(&self) -> (Value, PathBuf) {
        facts(&self.agent.cfg, &self.agent.meta, &self.dir, &self.cwd)
    }

    fn project(&self) -> Option<PathBuf> {
        session::info(&self.dir).and_then(|i| i.project()).map(PathBuf::from)
    }

    /// /add-dir and /remove-dir: the folders whose files @ completes, beside the project's own.
    fn additional_directory(&self, arg: &str, remove: bool) {
        let Some(project) = self.project() else {
            return self.report("Open a project to manage additional folders.", "dim");
        };
        let listed = |paths: &[PathBuf]| {
            if paths.is_empty() {
                return "No additional folders.".to_string();
            }
            let rows: Vec<_> = paths.iter().map(|p| p.display().to_string()).collect();
            format!("Additional folders for @ completion:\n{}", rows.join("\n"))
        };
        if arg.is_empty() {
            let now = session::additional_directories(&project, &session::load_settings());
            let usage = if remove { "/remove-dir FOLDER takes one off" } else { "/add-dir FOLDER adds one" };
            return self.report(&format!("{}\n{usage}", listed(&now)), "dim");
        }
        match session::set_additional_directory(&project, &self.cwd, arg, remove) {
            Ok(paths) => self.report(&listed(&paths), "dim"),
            Err(e) => self.report(&e, "err"),
        }
    }

    fn say(&self, text: &str) {
        self.renderer.lock().unwrap().dim(text);
    }

    fn input(&self) -> tui::Input {
        let mut input = tui::Input::project(&self.cwd, HELP, image_limit(&self.agent.cfg));
        input.add_roots(session::file_search_roots(&self.cwd, self.project().as_deref()));
        let settings = session::load_settings();
        input.configure_answer(settings.get("keys").and_then(|k| k.get("answer")));
        input.set_vim(settings.get("editor_mode").and_then(Value::as_str) == Some("vim"));
        input.bar_kind = settings
            .get("context_bar")
            .and_then(Value::as_str)
            .and_then(|s| meter::KINDS.into_iter().find(|kind| *kind == s))
            .unwrap_or("wide");
        input.commands.extend(crate::usercommands::available(&self.cwd, self.trusted()).into_iter().map(|cmd| {
            let suffix = if cmd.kind == "skill" { " (skill)" } else { "" };
            (format!("/{}", cmd.name), format!("{}{suffix}", render::clean(&cmd.description)))
        }));
        input
    }

    fn trusted(&self) -> bool {
        self.agent.cfg.get("project_instructions") != Some(&json!(false))
    }

    fn banner(&mut self) {
        self.draw_conversation(true, false, false)
    }

    fn draw_conversation(&mut self, resumed: bool, every: bool, redraw: bool) {
        let size = crate::background::suggestion::journal_size(&self.dir);
        let entries = render::replayed(crate::export::timeline(&self.dir));
        let width = crossterm::terminal::size().map(|(w, _)| w as usize).unwrap_or(80);
        let effort = self.agent.cfg.get("reasoning_effort").and_then(Value::as_str).unwrap_or("").to_string();
        let parts: Vec<String> = [self.agent.model(), effort].into_iter().filter(|p| !p.is_empty()).collect();
        let provider = self.agent.provider.name();
        let mut extra =
            if provider == crate::runtime::providers::RESPONSES { vec![] } else { vec![provider.to_string()] };
        // how the session signs, without the link for managing a plan
        let plan = render::plan_text(&self.agent);
        let plan = plan.split(" · Manage").next().unwrap_or_default();
        extra.push(plan.strip_prefix("Using ").unwrap_or(plan).to_string());
        let home = std::env::var("HOME").ok();
        let cwd = self.cwd.to_string_lossy().into_owned();
        let room = tui::banner_room(width);
        let about = tui::about_line(&parts, &extra, room);
        let place = tui::short_place(&cwd, home.as_deref(), room);
        // Like the original print, keep the chosen account, directory and logo layout across a resize.
        let lines = [about, place];
        let version = format!("{} (Rust)", crate::runtime::agent::RUST_VERSION);
        let banner = move |cols: usize| tui::banner_at(&version, &lines, cols, width >= tui::MARK_WIDTH + 24);
        let mut r = self.renderer.lock().unwrap();
        if let Some(log) = &self.log {
            let thinking = r.thinking.clone();
            *r = Renderer::screen(log.clone());
            r.thinking = thinking;
            log.clear();
            if redraw {
                log.write("\n")
            }
        }
        r.close_line();
        if let Some(log) = &self.log {
            log.print(false, Box::new(move |w, _| banner(w).join("\n") + "\n"));
        } else {
            for row in banner(width) {
                r.raw(&row);
            }
        }
        // what comes next is set apart from the welcome, as in Python
        r.mark_printed();
        self.hidden_steps =
            if self.agent.items.is_empty() { 0 } else { r.replay(&self.agent, &entries, resumed, every) };
        if self.log.is_none() {
            if let Some(problem) = session::credentials_problem(&self.agent.cfg) {
                r.notice(&problem, "warn");
            }
        }
        drop(r);
        self.drawn(size, &entries);
    }

    /// The session until the person leaves: on the full screen in a terminal, else with the input drawn in place
    /// below what was printed (the output goes to a file or a pipe).
    pub fn run(mut self, first: Option<String>) -> i32 {
        self.start_discovery();
        if std::io::stdout().is_terminal() {
            return Live::run(self, first);
        }
        self.banner();
        let mut input = self.input();
        let mut pending = first;
        loop {
            let line = match pending.take() {
                Some(l) => l,
                None => match tui::read_line(&mut input, &render::footer(&self.agent)) {
                    Ok(tui::Read::Line(l)) => l,
                    Ok(tui::Read::Quit) => break,
                    Ok(tui::Read::Model) => {
                        self.choose_model();
                        continue;
                    }
                    Err(e) => {
                        eprintln!("{e}");
                        break;
                    }
                },
            };
            self.refresh_window();
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            let expansion = expand_message(&self.cwd, self.trusted(), &line);
            if let Some(rest) = line.strip_prefix('!') {
                self.shell(rest);
            } else if is_command(&line) && expansion.is_none() {
                self.renderer.lock().unwrap().command(text);
                if text.split_whitespace().next() == Some("/vim") {
                    vim(&mut input, &self.renderer, text[4..].trim());
                    continue;
                }
                let previous = self.dir.clone();
                match self.command(text) {
                    Flow::Quit => break,
                    Flow::Go if previous != self.dir => input = self.input(),
                    Flow::Go => {}
                }
            } else {
                let message = input.drafts.compose(
                    &line,
                    expansion.as_deref().unwrap_or(&line),
                    &self.cwd,
                    image_limit(&self.agent.cfg),
                );
                self.send_message(&message, true);
            }
        }
        crate::hooks::session_end(&self.dir, &self.cwd);
        self.renderer.lock().unwrap().notice("Session saved · freehand -c resumes it here", "dim");
        0
    }

    fn name(&self) -> String {
        self.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// One turn on the full screen, in the worker thread (Python's `Session.start_turn`): the message, then what was
    /// queued after the model's last step as the next message, until a turn fails or is stopped. The messages the
    /// model did not get are said in the log and returned, for the input to take back.
    fn work(&mut self, mut message: Message) -> Vec<String> {
        let mut unsent = vec![];
        loop {
            if !self.send_message(&message, false) {
                // stopped or refused before the session took them (a stop between two turns, the session busy in
                // another process): they were never sent
                if !self.agent.submitted {
                    unsent.push(message.visible);
                }
                break;
            }
            let mut queued = self.queued.lock().unwrap();
            let messages = queued.pending(&self.agent);
            if messages.is_empty() {
                queued.open = false; // under the same lock: what comes now starts the next turn
                break;
            }
            message = Message {
                visible: messages.iter().map(|m| m.visible.as_str()).collect::<Vec<_>>().join("\n\n"),
                text: messages.iter().map(|m| m.text.as_str()).collect::<Vec<_>>().join("\n\n"),
                ..Default::default()
            };
        }
        // a failed or stopped turn leaves no message unseen for the next request (Python's return_pending)
        unsent.extend(self.close_queue());
        let mut r = self.renderer.lock().unwrap();
        if !unsent.is_empty() {
            let heads: Vec<String> = unsent
                .iter()
                .map(|t| crate::util::splitlines(t).next().unwrap_or("").chars().take(60).collect())
                .collect();
            r.info(&format!("Not sent: {} · back in the input", heads.join(" / ")), "dim");
        }
        r.close_line();
        unsent
    }

    /// After a turn ended in a bug (a panic in the worker): the session goes on, the turn is closed in the log, and
    /// what was queued goes back in the input.
    fn recover(&mut self) -> Vec<String> {
        self.queued.clear_poison();
        stopped_unexpectedly(&self.renderer, &self.stage, tui::take_panics());
        self.all_shown();
        self.close_queue()
    }

    /// The turn takes no more messages: those it did not deliver, out of the agent's inbox.
    fn close_queue(&mut self) -> Vec<String> {
        let mut queued = self.queued.lock().unwrap();
        queued.open = false;
        queued.pending(&self.agent).into_iter().map(|m| m.visible).collect()
    }

    /// Run one turn. True when the model replied or finished its task, false when the turn failed or was stopped.
    /// *clear_cancel*: a stop asked for before it starts is forgotten.
    pub fn send(&mut self, text: &str, clear_cancel: bool) -> bool {
        self.send_message(&Message::plain(text), clear_cancel)
    }

    fn send_message(&mut self, m: &Message, clear_cancel: bool) -> bool {
        let text = &m.text;
        self.catch_up_unless_running();
        if self.agent.sync() {
            self.fresh = self.agent.items.is_empty();
        }
        session::apply_conversation_settings(&mut self.agent);
        let mut body = text.to_string();
        if self.fresh {
            body = session::context_block(&self.cwd, 40000, self.trusted()) + &body;
        }
        {
            let mut r = self.renderer.lock().unwrap();
            r.user(m.visible.trim(), &m.labels);
            for note in &m.problems {
                r.info(&render::clean(note), "warn");
            }
        }
        let parts = m.images.iter().filter_map(|b| crate::runtime::images::image_part(b)).collect();
        watch_interrupts(&self.agent.shared);
        let t0 = std::time::Instant::now();
        let (mut seen, mut missed) = (None, false);
        let result = self.agent.submit_guarded(
            &body,
            parts,
            clear_cancel,
            Agent::interrupted_with_reply,
            |agent| {
                // another window's turn ended between the look above and the lock
                missed = !self.seen.is_current(&agent.h);
                for bytes in &m.images {
                    store_image(&agent.h, bytes)?;
                }
                Checkpoint::begin(agent, self.snapshots.clone(), text)
            },
            |checkpoint, agent| {
                Checkpoint::finish(checkpoint, agent);
                // still under the session lock, so nothing another window does next is taken for shown
                seen = Some(follow::Seen::all(&agent.h));
            },
        );
        self.questions.finish_turn(result.as_ref().is_ok_and(|(s, _)| matches!(s.as_str(), "replied" | "done")));
        if matches!(result, Err(TurnError::Cancelled)) {
            self.questions.clear();
        }
        if let Some(seen) = seen {
            self.seen = if missed { follow::Seen::stale() } else { seen };
        }
        if !self.snap_warned {
            if let Some(note) = self.snapshots.disabled() {
                self.renderer.lock().unwrap().notice(&note, "warn");
                self.snap_warned = true;
            }
        }
        // the context goes with the first message the session takes, not with one stopped before it
        if self.agent.submitted {
            self.fresh = false;
        }
        // a context edit just before the end plays out first; a stopped or failed turn cuts it short
        self.stage.wait(&self.renderer, result.is_err());
        match result {
            Ok((status, summary)) => {
                let elapsed = t0.elapsed().as_secs_f64();
                crate::hooks::post_turn(&self.dir, &self.cwd, &status, elapsed);
                let mut r = self.renderer.lock().unwrap();
                let replied = status == "replied" || status == "done";
                if replied {
                    r.finish_reply(&summary);
                    self.titling.start(&self.dir, text, &summary, |_| {});
                }
                r.end_turn(&status, &summary, elapsed);
                // Python checks the last reported usage here, even if the footer shows an edit estimate.
                let used = self.agent.meta.get("last_context_tokens").and_then(Value::as_f64).unwrap_or_default();
                if let Some(window) = self.agent.cfg.get("context_window").and_then(Value::as_f64) {
                    if window > 0.0 && used >= 0.85 * window && status != "context_full" {
                        r.notice(
                            &format!(
                                "The context is {:.0}% full. The model sees this too and can trim its transcript; \
                                 /context lets you do it.",
                                100.0 * used / window
                            ),
                            "warn",
                        );
                    }
                }
                drop(r);
                notify(elapsed, &status);
                replied
            }
            Err(TurnError::Cancelled) => {
                self.renderer.lock().unwrap().interrupted();
                false
            }
            Err(e) => {
                self.renderer.lock().unwrap().close_turn(vec![crate::rich::seg(e.to_string(), "err")]);
                false
            }
        }
    }

    /// The folder the model works in: commands typed with `!` run there too.
    fn workdir(&self) -> PathBuf {
        self.agent.cfg.get("workdir").and_then(Value::as_str).map(PathBuf::from).unwrap_or_else(|| self.cwd.clone())
    }

    /// `!command`: run it here and share what it printed with the model.
    fn shell(&mut self, rest: &str) {
        let (command, share) = shell_command(rest);
        if command.is_empty() {
            return;
        }
        let output =
            run_shell(&self.renderer, command, &self.workdir(), self.log.as_deref(), shell_limit(&self.agent.cfg));
        if let Some(shared) = output.filter(|_| share) {
            self.share_output(&shared);
        }
    }

    fn share_output(&mut self, shared: &str) {
        self.catch_up_unless_running();
        match self.agent.add_user_context(shared) {
            Ok(()) => {
                self.all_shown(); // an edit made with /context is taken up and reported here
                self.report("The model will see this output with your next message (!! runs without sharing).", "dim");
            }
            Err(TurnError::SessionBusy(_)) => self.renderer.lock().unwrap().warn(
                "The model is working on this session in another Freehand window or terminal; this output was not \
                shared.",
            ),
            Err(e) => self.renderer.lock().unwrap().error(&e.to_string()),
        }
    }

    /// Ask in the terminal, leaving the full screen for the question when the session is on it.
    fn ask<T>(&self, f: impl FnOnce() -> T) -> T {
        if self.log.is_some() {
            tui::suspended(f)
        } else {
            f()
        }
    }

    fn command(&mut self, text: &str) -> Flow {
        let (name, arg) = text.split_once(char::is_whitespace).map(|(a, b)| (a, b.trim())).unwrap_or((text, ""));
        match name {
            "/quit" | "/exit" | "/q" => return Flow::Quit,
            "/help" | "/?" => self.renderer.lock().unwrap().help(HELP),
            "/login" => {
                self.login();
            }
            "/logout" => self.logout(),
            "/new" | "/clear" => self.new_session(),
            "/resume" if self.log.is_some() && arg.is_empty() => self.session_picker(),
            "/resume" => {
                let mut say = |m: &str| if self.log.is_some() { self.report(m, "dim") } else { eprintln!("{m}") };
                if let Some(d) = pick_session(&self.cwd, Some(arg), false, false, &mut say) {
                    self.switch_to(d);
                }
            }
            "/fork" | "/branch" => self.fork(),
            "/titles" => self.titles(arg),
            "/rename" => {
                if arg.is_empty() {
                    self.report("Usage: /rename <title>", "dim");
                } else if let Err(e) = session::set_title(&self.dir, arg) {
                    self.renderer.lock().unwrap().error(&e.to_string());
                } else {
                    self.report(&format!("Renamed: {arg}"), "dim");
                }
            }
            "/status" => self.renderer.lock().unwrap().status(&self.agent.cfg, &self.agent.meta, &self.cwd, &self.dir),
            "/usage" => self.renderer.lock().unwrap().usage(&self.agent.meta),
            "/model" => self.set_model(arg),
            "/effort" => self.set_effort(arg),
            "/theme" => theme(&self.renderer, self.log.as_deref(), arg),
            "/thinking" => thinking(&self.renderer, self.log.as_deref(), arg),
            "/copy" => clipboard::copy(&self.dir, self.log.as_deref(), &self.renderer, arg),
            "/diff" => self.diff(arg),
            "/undo" => self.undo(),
            "/context" => self.edit_context(),
            "/export" => {
                let home = crate::util::home_dir();
                let target = if arg.is_empty() {
                    self.cwd.join(format!("freehand-{}.html", self.name()))
                } else if let Some(path) = arg.strip_prefix("~/") {
                    home.join(path)
                } else {
                    self.cwd.join(arg)
                };
                let md = target
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"));
                let text =
                    if md { session::export_markdown(&self.dir, 60) } else { crate::export::export_html(&self.dir) };
                match std::fs::write(&target, text) {
                    Ok(()) => {
                        let shown = if arg.is_empty() || arg.starts_with(['/', '~']) {
                            tui::short_place(&target.to_string_lossy(), home.to_str(), 0)
                        } else {
                            arg.to_string()
                        };
                        self.report(&format!("Saved {shown}"), "");
                    }
                    Err(e) => self.renderer.lock().unwrap().error(&e.to_string()),
                }
            }
            "/mcp" => self.mcp(arg),
            "/add-dir" | "/remove-dir" => self.additional_directory(arg, name == "/remove-dir"),
            "/skills" => self.renderer.lock().unwrap().skills(&self.cwd, self.trusted()),
            _ => unknown(&mut self.renderer.lock().unwrap(), name),
        }
        Flow::Go
    }

    /// /context: the model's editable transcript in $EDITOR; the edit is adopted before the next call.
    fn edit_context(&mut self) {
        let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "vi".into());
        let path = self.dir.join("transcript.json");
        let Some(args) = shlex::split(&editor).filter(|a| !a.is_empty()) else {
            return self.report("Invalid editor command.", "err");
        };
        let _lock = match self.agent.session_lock() {
            Ok(lock) => lock,
            Err(e) => return self.report(&e.to_string(), "err"),
        };
        self.catch_up();
        let before = std::fs::read(&path).unwrap_or_default();
        let mut command = Command::new(&args[0]);
        command.args(&args[1..]).arg(&path);
        let status = self.ask(|| tui::editor(&mut command));
        if let Err(e) = status {
            return self.report(&format!("cannot start {editor}: {e}"), "err");
        }
        let note = if std::fs::read(&path).unwrap_or_default() == before {
            "The context is unchanged."
        } else {
            "Your edits are sent with the next message (an invalid edit is reported and ignored)."
        };
        self.report(note, "dim");
    }
}

fn facts(cfg: &Map<String, Value>, meta: &Map<String, Value>, dir: &Path, cwd: &Path) -> (Value, PathBuf) {
    let m = |k: &str| meta.get(k).cloned().unwrap_or(json!(0));
    let elapsed = meta.get("t0").and_then(Value::as_f64).map(|t| (crate::util::now() - t).max(0.0));
    let payload = json!({"session":dir.file_name().unwrap_or_default().to_string_lossy(),"cwd":cwd,
        "model":cfg.get("model"),"provider":cfg.get("provider"),"effort":cfg.get("reasoning_effort"),
        "last_context_tokens":m("last_context_tokens"),"context_window":cfg.get("context_window"),
        "input_tokens":m("input_tokens"),"output_tokens":m("output_tokens"),"cost_usd":m("cost_usd"),
        "elapsed_s":elapsed.map(|t| crate::util::round(t, 1)),"status":meta.get("status")});
    (payload, cwd.into())
}

fn vim(input: &mut tui::Input, renderer: &Mutex<Renderer>, arg: &str) {
    let on = match arg {
        "on" => true,
        "off" => false,
        _ => !input.vim(),
    };
    input.set_vim(on);
    let mut r = renderer.lock().unwrap();
    if let Err(e) = session::save_setting("editor_mode", json!(if on { "vim" } else { "emacs" })) {
        r.error(&e);
    }
    let msg = if on {
        "Vim keys in the input: Esc for normal mode (Esc there stops the model), i to type again. /vim turns them off."
    } else {
        "The usual keys in the input again."
    };
    r.info(msg, "dim");
}

fn theme(renderer: &Mutex<Renderer>, log: Option<&tui::ScreenLog>, arg: &str) {
    let names = crate::theme::NAMES;
    let settings = session::load_settings();
    let mut current = settings.get("theme").and_then(Value::as_str).filter(|s| names.contains(s)).unwrap_or("auto");
    let mut value = arg;
    if arg.is_empty() {
        let rows = names
            .iter()
            .map(|&n| {
                let mut notes = vec![];
                if current == n {
                    notes.push("current");
                }
                if n == "auto" {
                    notes.push("follow terminal appearance; /theme auto refreshes the background");
                }
                (n.to_string(), notes.join(" · "))
            })
            .collect();
        let index = names.iter().position(|m| *m == current).unwrap_or_default();
        let picker = tui::Choices::new("Theme", rows).initial(index).fixed();
        value = log.and_then(|l| picker.pick(l)).map(|i| names[i]).unwrap_or("");
    }
    let mut r = renderer.lock().unwrap();
    if names.contains(&value) {
        if value == "auto" && log.is_some() {
            crate::theme::follow();
        } else {
            crate::theme::select(value);
        }
        current = value;
        if let Err(e) = session::save_setting("theme", json!(value)) {
            r.error(&e);
        }
        if log.is_some() {
            tui::appearance::refresh();
        }
    } else if !value.is_empty() {
        r.info("/theme takes one of: auto, dark, light", "err");
    }
    r.info(&format!("Theme: {current}"), "");
}

fn thinking_setting() -> String {
    session::load_settings()
        .get("show_thinking")
        .and_then(Value::as_str)
        .filter(|m| matches!(*m, "off" | "titles" | "full"))
        .unwrap_or("titles")
        .into()
}

fn thinking(renderer: &Mutex<Renderer>, log: Option<&tui::ScreenLog>, arg: &str) {
    let modes = ["titles", "full", "off"];
    let current = renderer.lock().unwrap().thinking.clone();
    let mut value = arg;
    if arg.is_empty() {
        let about = [
            "not in the conversation (the default; -p prints one line per step)",
            "each step's whole summary in the conversation",
            "nothing anywhere",
        ];
        let rows = modes.iter().zip(about).map(|(name, about)| (name.to_string(), about.into())).collect();
        let at = modes.iter().position(|m| *m == current).unwrap_or_default();
        let picker = tui::Choices::new("Reasoning summaries", rows).initial(at).fixed();
        value = log.and_then(|l| picker.pick(l)).map(|i| modes[i]).unwrap_or(&current);
    }
    let mut r = renderer.lock().unwrap();
    if !modes.contains(&value) {
        r.info("use one of: titles, full, off", "err");
        value = &current;
    }
    r.thinking = value.to_string();
    if let Err(e) = session::save_setting("show_thinking", json!(value)) {
        r.error(&e)
    }
    r.info(&format!("Reasoning summaries: {value} (the full text is always kept in the transcript)"), "");
}

fn unknown(r: &mut Renderer, name: &str) {
    r.dim(&format!("Unknown command {name}; /help lists them."));
}

fn expand_message(cwd: &Path, trusted: bool, line: &str) -> Option<String> {
    if !is_command(line) {
        // Skills named in the middle of a message. A leading space sends a command's name as text.
        return (!line.trim_start().starts_with('/')).then(|| crate::usercommands::expand(cwd, line, trusted))?;
    }
    let name = line.split_whitespace().next().unwrap_or("");
    if HELP.iter().any(|(key, _)| *key == canonical(name)) {
        return None;
    }
    crate::usercommands::expand(cwd, line, trusted)
}

fn is_command(line: &str) -> bool {
    let Some(word) = line.strip_prefix('/').and_then(|s| s.split_whitespace().next()) else { return false };
    if line[1..].starts_with(char::is_whitespace) {
        return false;
    }
    word == "?" || word.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn shell_command(rest: &str) -> (&str, bool) {
    rest.strip_prefix('!').map(|cmd| (cmd.trim(), false)).unwrap_or((rest.trim(), true))
}

fn canonical(name: &str) -> &str {
    match name {
        "/exit" | "/q" => "/quit",
        "/clear" => "/new",
        "/branch" => "/fork",
        "/?" => "/help",
        _ => name,
    }
}

/// Run what the person typed, with a live tail when the terminal is on the full screen. Only a completed
/// command produces context for the model.
fn run_shell(
    renderer: &Mutex<Renderer>,
    command: &str,
    workdir: &Path,
    log: Option<&tui::ScreenLog>,
    limit: usize,
) -> Option<String> {
    let head = render::clean(command.lines().next().unwrap_or_default());
    let title = format!("Running {}", head.chars().take(48).collect::<String>());
    let result = crate::inputs::Shell::start(command, workdir, limit)
        .and_then(|mut child| tui::wait_shell(log, &title, &mut child));
    if log.is_some() {
        tui::drawn_over();
    }
    let mut r = renderer.lock().unwrap();
    let (rc, output) = match result {
        Ok(Some(status)) => status,
        Ok(None) => {
            r.notice(&format!("stopped: {}", head.chars().take(60).collect::<String>()), "warn");
            return None;
        }
        Err(e) => {
            r.error(&format!("Shell command failed: {e}"));
            return None;
        }
    };
    r.shell(command, rc, &output);
    Some(format!("I ran this command myself:\n$ {command}\n{}\n[exit {rc}]", output.trim_end()))
}

fn shell_limit(cfg: &Map<String, Value>) -> usize {
    cfg.get("tool_output_max_chars").and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(40000) as usize
}

/// How often the screen is drawn while the model works (Python's `_animate`: the activity line's light moves 30
/// times a second), and how long it waits for a key between turns.
const TICK: Duration = Duration::from_micros(1_000_000 / 30);
const IDLE: Duration = Duration::from_millis(250);
/// How long leaving waits for a stopped turn to end (Python's `worker.join(30)`).
const STOPPING_FOR: Duration = Duration::from_secs(30);

/// What a turn hands back when it ends: the session, and the messages the model did not get.
struct Turned {
    repl: Repl,
    unsent: Vec<String>,
}

/// The session as it was when the running turn started, for what is shown and done meanwhile.
struct Snapshot {
    footer: tui::Footer,
    cfg: Map<String, Value>,
    meta: Map<String, Value>,
    name: String,
    cwd: PathBuf,
    workdir: PathBuf,
    dir: PathBuf,
    snapshots: Snapshots,
    trusted: bool,
    questions: Asked,
}

/// A turn under way: where it ends, its agent's cancel flag and inbox, and the session as it started.
struct Running {
    done: Receiver<Turned>,
    shared: Arc<Shared>,
    was: Snapshot,
    /// When it started (Unix seconds), for the activity line's clock.
    t0: f64,
    /// The person stopped it: the activity line says so, and no longer offers the key.
    stopping: bool,
}

/// The interactive session on one fixed full screen, as the Python Freehand runs it in a terminal (`Session` with a
/// `ScreenLog`): what it prints goes to a log drawn above the input, and the input stays live while the model works.
/// A turn runs in a worker thread that takes the session along and hands it back when the turn ends, as `chat.rs`
/// does for the window. Meanwhile Enter queues a message for the model's next step, ↑ takes the last one back,
/// Ctrl-C or Esc stop the turn, and the commands that need nothing of the session run; the others wait in the
/// input. On leaving, the log is written to the terminal, where it stays in the scrollback.
struct Live {
    /// None while a turn runs: the worker has it.
    repl: Option<Repl>,
    log: Arc<tui::ScreenLog>,
    renderer: Arc<Mutex<Renderer>>,
    queued: Arc<Mutex<Queue>>,
    stage: Arc<Staging>,
    input: tui::Input,
    turn: Option<Running>,
    status: crate::hooks::StatusLine,
}

impl Live {
    fn run(mut repl: Repl, first: Option<String>) -> i32 {
        let log = Arc::new(tui::ScreenLog::default());
        let mut r = Renderer::screen(log.clone());
        r.thinking = thinking_setting();
        *repl.renderer.lock().unwrap() = r;
        repl.on_screen(log.clone());
        let mut screen = match tui::FullScreen::enter() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        // A signal should stop a turn without leaving the alternate screen up.
        watch_interrupts(&repl.agent.shared);
        let settings = session::load_settings();
        tui::mouse(settings.get("mouse") != Some(&Value::Bool(false)));
        crate::theme::select(settings.get("theme").and_then(Value::as_str).unwrap_or("auto"));
        tui::appearance::refresh();
        log.reflow(screen.size().0);
        repl.banner();
        crate::herdr::begin(&repl.dir);
        if session::credentials_problem(&repl.agent.cfg).is_some() {
            crate::herdr::blocked("auth", "Sign in to a model provider");
            repl.login();
            crate::herdr::idle();
        }
        let input = repl.input();
        let mut live = Live {
            renderer: repl.renderer.clone(),
            queued: repl.queued.clone(),
            stage: repl.stage.clone(),
            log,
            repl: Some(repl),
            input,
            turn: None,
            status: Default::default(),
        };
        live.status.trigger();
        session::sync_catalog_later();
        if let Err(e) = live.keys(&mut screen, first) {
            live.renderer.lock().unwrap().error(&e.to_string());
        }
        live.leave(screen)
    }

    /// Draw, read a key, act on it, until the person leaves.
    fn keys(&mut self, screen: &mut tui::FullScreen, first: Option<String>) -> std::io::Result<()> {
        crate::markdown::warm_syntax();
        self.input.prewarm_files();
        self.sync_window();
        if let Some(text) = first {
            if self.submit(&text) == Flow::Quit {
                return Ok(());
            }
        }
        let is_coalescable = |k: &tui::Key| {
            matches!(
                k,
                tui::Key::Char(_)
                    | tui::Key::Paste(_)
                    | tui::Key::Mouse(_)
                    | tui::Key::Backspace
                    | tui::Key::Delete
                    | tui::Key::Left
                    | tui::Key::Right
                    | tui::Key::Up
                    | tui::Key::Down
                    | tui::Key::PageUp
                    | tui::Key::PageDown
            )
        };
        let mut pending: Option<tui::Key> = None;
        loop {
            if !self.collect() {
                return Ok(()); // the worker is gone without the session
            }
            self.sync_window();
            let playing = tick_stage(&self.stage, &self.renderer, tui::take_panics);
            if let Some(repl) = self.repl.as_mut().filter(|_| !playing) {
                repl.follow();
            }
            let footer = {
                let stage = self.stage.lock();
                self.input.slam = stage.slam.clone();
                self.footer_with(&stage)
            };
            let now = Instant::now();
            self.input.busy = self.turn.is_some();
            self.queued.lock().unwrap().sync_visible(&mut self.input.queued);
            self.sync_questions();
            self.sync_status();
            let (width, height) = screen.size();
            self.log.reflow(width);
            self.input.height = height;
            self.input.activity = self.activity(width);
            let frame = tui::input_frame(&self.input, width, &footer, now);
            screen.draw_composed(&self.log, &frame, (width, height))?;
            // while the model works what it prints is drawn as it comes; between turns only keys and notes change
            let wait = if playing {
                Some(Duration::from_secs_f64(1.0 / meter::REFRESH))
            } else if self.input.busy {
                Some(TICK)
            } else if self.repl.as_ref().is_some_and(|r| r.window_refresh.is_some()) {
                Some(self.input.next_wake(now).map_or(IDLE, |w| w.min(IDLE)))
            } else {
                // wake for what another window does with this session
                Some(self.input.next_wake(now).map_or(follow::FOLLOW, |w| w.min(follow::FOLLOW)))
            };
            let mut key = match pending.take() {
                Some(k) => k,
                None => match self.input.read_key(wait)? {
                    Some(k) => k,
                    None => continue,
                },
            };
            // Coalesce buffered edit/scroll bursts before redrawing, drawing first before Submit/Esc/commands.
            for batch in 0..64 {
                // The worker can finish between drawing the frame and receiving a key. Handle it with
                // the returned session and draft, especially for Ctrl-D, Esc, and between-turn commands.
                if !self.collect() {
                    return Ok(());
                }
                let coalescable = is_coalescable(&key);
                if !self.process_key(screen, key)? {
                    return Ok(());
                }
                if !coalescable || batch + 1 == 64 {
                    break;
                }
                let Some(next) = self.input.try_read_key() else { break };
                if !is_coalescable(&next) {
                    pending = Some(next);
                    break;
                }
                key = next;
            }
        }
    }

    /// Handle one key event; returns `Ok(false)` when the user quits.
    fn process_key(&mut self, screen: &mut tui::FullScreen, key: tui::Key) -> std::io::Result<bool> {
        if key == tui::Key::Redraw {
            screen.invalidate();
        }
        if key == tui::Key::Expand {
            if let Some(repl) = self.repl.as_mut().filter(|r| r.hidden_steps > 0) {
                // Toggle expanded before replaying all hidden steps so we render once instead of twice.
                let expanded = self.log.flip_expanded();
                repl.draw_conversation(false, true, true);
                let msg = if expanded {
                    "Showing every command and its output · ctrl+o to fold"
                } else {
                    "Commands folded · ctrl+o to show them"
                };
                self.input.flash(msg, Duration::from_secs(4), Instant::now());
                return Ok(true);
            }
        }
        if let Some(outcome) = self.input.answer_key(&key, Instant::now()) {
            if let tui::Outcome::Answer(id, answers) = outcome {
                self.answer(&id, answers);
            }
            return Ok(true);
        }
        if self.input.navigate(&key, &self.log, Instant::now()) {
            return Ok(true);
        }
        if self.input.rewind_key(&key, Instant::now()) {
            if let Some(repl) = self.repl.as_mut() {
                if let Some(text) = repl.rewind() {
                    self.input.put(&text)
                }
            }
            return Ok(true);
        }
        let ctrl_x = std::mem::take(&mut self.input.ctrl_x);
        match key {
            tui::Key::History if !self.input.menu_visible() => {
                self.input.history_search(&self.log);
                return Ok(true);
            }
            tui::Key::CtrlX => {
                self.input.ctrl_x = true;
                return Ok(true);
            }
            tui::Key::Editor | tui::Key::End if key == tui::Key::Editor || ctrl_x => {
                self.input.edit_draft();
                return Ok(true);
            }
            tui::Key::Suspend => {
                let _ = tui::suspended(|| nix::sys::signal::raise(nix::sys::signal::Signal::SIGTSTP));
                return Ok(true);
            }
            _ => {}
        }
        match self.input.handle(key, Instant::now()) {
            tui::Outcome::Edit => {}
            tui::Outcome::Submit(text) => {
                if self.submit(&text) == Flow::Quit {
                    return Ok(false);
                }
            }
            tui::Outcome::Quit => return Ok(false),
            tui::Outcome::Model => {
                if let Some(repl) = self.repl.as_mut() {
                    repl.choose_model();
                }
            }
            tui::Outcome::Stop => {
                if let Some(t) = self.turn.as_mut() {
                    t.stopping = true;
                    t.shared.cancel();
                }
            }
            tui::Outcome::TakeBack => self.take_back(),
            tui::Outcome::Answer(..) => {}
        }
        Ok(true)
    }

    fn questions(&self) -> Option<&Asked> {
        self.repl.as_ref().map(|r| &r.questions).or_else(|| self.turn.as_ref().map(|t| &t.was.questions))
    }

    fn sync_questions(&mut self) {
        let Some(questions) = self.questions().cloned() else { return };
        self.input.sync_asks(questions.snapshot());
        if let Some((id, drafted)) = self.input.answer_draft() {
            questions.draft(id, drafted);
        }
    }

    fn sync_status(&mut self) {
        let (repl, turn) = (&self.repl, &self.turn);
        self.status.tick(turn.is_none(), || match (repl, turn) {
            (Some(r), _) => r.facts(),
            (_, Some(t)) => facts(&t.was.cfg, &t.was.meta, &t.was.dir, &t.was.cwd),
            _ => (Value::Null, PathBuf::from(".")),
        });
        self.input.status_line = self.status.line();
    }

    /// Give the model its answers: to the call that waits for them, or as the person's message. An answer is plain
    /// text, not a slash command, a shell command or a file mention.
    fn answer(&mut self, id: &str, answers: Option<Vec<String>>) {
        let Some(questions) = self.questions().cloned() else { return };
        if let Err(e) = questions.answer(id, answers) {
            self.input.flash(&e, Duration::from_secs(4), Instant::now());
        }
        for text in std::mem::take(&mut *questions.host.0.lock().unwrap()) {
            let message = Message::plain(&text);
            if self.repl.is_some() {
                self.start(message);
            } else {
                self.queue(message);
            }
        }
    }

    /// The session's context window, for the stage: kept up between turns, and set as a turn starts, since a message
    /// given with the command starts one before the screen's loop. Only the full screen sets it: with no window an
    /// edit is not held, as there is no screen to play it.
    fn sync_window(&mut self) {
        if let Some(repl) = &mut self.repl {
            repl.refresh_window();
            let window = repl.agent.cfg.get("context_window").and_then(Value::as_f64).filter(|w| *w > 0.0);
            self.stage.lock().window = window;
        }
    }

    /// The activity line and what is under it while the model works (Python's `Session.activity`), read off the
    /// renderer; nothing between turns.
    fn activity(&self, width: usize) -> Vec<String> {
        let Some(t) = &self.turn else { return vec![] };
        let now = crate::util::now();
        // Keep the UI loop responsive if the worker holds the renderer mutex (e.g. during syntax highlighting).
        let mut r = match self.renderer.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return self.input.activity.clone(),
        };
        let doing = tui::Doing {
            doing: if t.stopping { "Stopping".into() } else { r.doing(now) },
            elapsed: now - t.t0,
            chars: r.stream_chars,
            stopping: t.stopping,
            command: r.running(now),
        };
        tui::activity_rows(&doing, now, width)
    }

    /// The last usage reported by the worker, or an estimate if the context has changed since then.
    fn footer_with(&self, stage: &Stage) -> tui::Footer {
        match (&self.repl, &self.turn) {
            (Some(repl), _) => render::footer(&repl.agent),
            // after a context edit, the estimate the stage landed on
            (None, Some(t)) => {
                let footer = stage
                    .usage
                    .as_ref()
                    .map(|m| render::footer_of(&t.was.cfg, m))
                    .unwrap_or_else(|| t.was.footer.clone());
                tui::Footer { level: stage.estimate.or(footer.level), ..footer }
            }
            (None, None) => tui::Footer { model: String::new(), level: None, tail: String::new() },
        }
    }

    /// What Enter sent: a `!` command, a slash command, or a message, sent as a turn between turns and queued for
    /// the model's next step during one (Python's `Session.handle`).
    fn submit(&mut self, line: &str) -> Flow {
        let text = line.trim();
        if text.is_empty() {
            return Flow::Go;
        }
        if let Some(rest) = line.strip_prefix('!') {
            let (command, share) = shell_command(rest);
            match (self.repl.as_mut(), &self.turn) {
                (Some(repl), _) => repl.shell(rest),
                (None, Some(t)) if !command.is_empty() => {
                    let Some(told) =
                        run_shell(&self.renderer, command, &t.was.workdir, Some(&self.log), shell_limit(&t.was.cfg))
                    else {
                        return Flow::Go;
                    };
                    if !share {
                        return Flow::Go;
                    }
                    let q = self.queued.lock().unwrap();
                    if q.open {
                        // the model still works: the output goes to it at its next step
                        t.shared.queue_message(&told, vec![]);
                        drop(q);
                        self.renderer
                            .lock()
                            .unwrap()
                            .info("The model will see this output at its next step (!! runs without sharing).", "dim");
                        return Flow::Go;
                    }
                    // the turn ended while the command ran: the output goes to the session, as between turns
                    drop(q);
                    if let Ok(ended) = t.done.recv() {
                        self.finished(ended);
                    }
                    if let Some(repl) = self.repl.as_mut() {
                        repl.share_output(&told);
                    }
                }
                _ => {}
            }
            return Flow::Go;
        }
        let expansion = match (&self.repl, &self.turn) {
            (Some(r), _) => expand_message(&r.cwd, r.trusted(), line),
            (_, Some(t)) => expand_message(&t.was.cwd, t.was.trusted, line),
            _ => None,
        };
        if is_command(line) && expansion.is_none() {
            self.renderer.lock().unwrap().command(text);
            let (name, arg) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
            if !HELP.iter().any(|(key, _)| *key == canonical(name)) {
                let commands: Vec<_> = self.input.commands.iter().map(|r| r.0.clone()).collect();
                let near = models::close(name, &commands, 0.6)
                    .first()
                    .map(|m| format!(" Did you mean {m}?"))
                    .unwrap_or_default();
                let note = format!("No command {name}.{near} /help lists them; a space first sends it to the model.");
                self.renderer.lock().unwrap().info(&note, "warn");
                self.input.put(text);
                return Flow::Go;
            }
            if name == "/vim" {
                vim(&mut self.input, &self.renderer, arg.trim());
                return Flow::Go;
            }
            if name == "/mouse" {
                let enabled = match arg.trim() {
                    "on" => true,
                    "off" => false,
                    _ => !tui::mouse_enabled(),
                };
                tui::mouse(enabled);
                let mut r = self.renderer.lock().unwrap();
                if let Err(e) = session::save_setting("mouse", json!(enabled)) {
                    r.error(&e);
                }
                let note = if enabled {
                    "Mouse on: the wheel scrolls the conversation and a drag copies (Option-drag selects as the \
                     terminal does). /mouse turns it off."
                } else {
                    "Mouse off: select and copy as the terminal does; PgUp and PgDn scroll. /mouse turns it on."
                };
                r.info(note, "dim");
                return Flow::Go;
            }
            return match self.repl.as_mut() {
                Some(repl) => {
                    let before = repl.dir.clone();
                    let flow = repl.command(text);
                    if repl.dir != before || matches!(name, "/add-dir" | "/remove-dir") {
                        self.input = repl.input();
                    }
                    self.status.trigger();
                    flow
                }
                None => self.command_meanwhile(text),
            };
        }
        if let Some(repl) = self.repl.as_mut() {
            if session::credentials_problem(&repl.agent.cfg).is_some() {
                self.input.put(line);
                if repl.login() {
                    repl.report("Your message is back in the input: Enter sends it.", "dim");
                }
                return Flow::Go;
            }
        }
        let cwd = match (&self.repl, &self.turn) {
            (Some(r), _) => &r.cwd,
            (_, Some(t)) => &t.was.cwd,
            _ => return Flow::Go,
        };
        let message =
            self.input.drafts.compose(line, expansion.as_deref().unwrap_or(line), cwd, self.input.image_limit);
        if self.repl.is_some() {
            self.start(message);
        } else if !message.images.is_empty() {
            self.renderer.lock().unwrap().notice(
                "Images go with a new message once the model is done (esc stops it); \
                 your message is back in the input.",
                "warn",
            );
            self.input.put(line);
        } else {
            self.queue(message);
        }
        Flow::Go
    }

    /// A command typed while the model works (Python's `BUSY_OK`): those that need nothing of the session run, the
    /// others go back in the input, where Enter runs them once the model is done.
    fn command_meanwhile(&mut self, text: &str) -> Flow {
        let (name, arg) = text.split_once(char::is_whitespace).map(|(a, b)| (a, b.trim())).unwrap_or((text, ""));
        let name = canonical(name);
        let Some(t) = &self.turn else { return Flow::Go };
        if matches!(name, "/status" | "/usage") {
            let usage = self.stage.lock().usage.clone();
            let meta = usage.as_ref().unwrap_or(&t.was.meta);
            let mut r = self.renderer.lock().unwrap();
            if name == "/status" {
                r.status(&t.was.cfg, meta, &t.was.cwd, &t.was.dir)
            } else {
                r.usage(meta)
            }
            return Flow::Go;
        }
        if name == "/theme" {
            theme(&self.renderer, Some(&self.log), arg);
            return Flow::Go;
        }
        if name == "/thinking" {
            thinking(&self.renderer, Some(&self.log), arg);
            return Flow::Go;
        }
        if name == "/copy" {
            clipboard::copy(&t.was.dir, Some(&self.log), &self.renderer, arg);
            return Flow::Go;
        }
        if name == "/diff" {
            recovery::diff(&t.was.snapshots, &self.renderer, arg);
            return Flow::Go;
        }
        let mut r = self.renderer.lock().unwrap();
        match name {
            "/quit" => return Flow::Quit,
            "/help" => r.help(HELP),

            "/skills" => r.skills(&t.was.cwd, t.was.trusted),
            _ if HELP.iter().any(|(c, _)| *c == name) => {
                r.info(
                    &format!("{name} runs once the model is done; it is back in the input (esc stops the model)"),
                    "dim",
                );
                drop(r);
                self.input.put(text);
            }
            _ => unknown(&mut r, name),
        }
        Flow::Go
    }

    /// Send *text* as a turn: the session goes to a worker thread until the turn ends.
    fn start(&mut self, message: Message) {
        self.sync_window();
        let Some(mut repl) = self.repl.take() else { return };
        let shared = repl.agent.shared.clone();
        // from here on a stop is kept, also one that comes before the worker calls the model (Python's start_turn)
        repl.agent.reset_cancel();
        let was = Snapshot {
            footer: render::footer(&repl.agent),
            cfg: repl.agent.cfg.clone(),
            meta: repl.agent.meta.clone(),
            name: repl.name(),
            cwd: repl.cwd.clone(),
            workdir: repl.workdir(),
            dir: repl.dir.clone(),
            snapshots: repl.snapshots.clone(),
            trusted: repl.trusted(),
            questions: repl.questions.clone(),
        };
        self.queued.lock().unwrap().open = true;
        {
            let mut stage = self.stage.lock();
            stage.usage = None;
            stage.estimate = None;
        }
        {
            let mut r = self.renderer.lock().unwrap();
            r.start_turn();
            r.server = render::netloc(repl.agent.cfg.get("api_base").and_then(Value::as_str).unwrap_or(""));
        }
        let (tx, done) = mpsc::channel();
        std::thread::Builder::new()
            .name("freehand-turn".into())
            .spawn(move || {
                let unsent = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| repl.work(message))) {
                    Ok(unsent) => unsent,
                    Err(_) => repl.recover(),
                };
                let _ = tx.send(Turned { repl, unsent });
            })
            .expect("a thread for the turn");
        self.turn = Some(Running { done, shared, was, t0: crate::util::now(), stopping: false });
        crate::herdr::working();
    }

    /// A message typed while the model works: it gets it at its next step. A turn that has just given back what it
    /// did not deliver takes nothing more: the message starts the next turn.
    fn queue(&mut self, message: Message) {
        let Some(t) = &self.turn else { return };
        let mut q = self.queued.lock().unwrap();
        if q.open {
            t.shared.queue_message(&message.text, vec![]);
            q.messages.push(message);
            return;
        }
        drop(q);
        if let Ok(ended) = t.done.recv() {
            self.finished(ended);
            self.start(message);
        }
    }

    /// ↑ on an empty input while messages wait: the last one back into the input, unless the model has it already.
    fn take_back(&mut self) {
        let Some(t) = &self.turn else { return };
        let mut q = self.queued.lock().unwrap();
        let back = q.messages.last().filter(|m| q.open && t.shared.unqueue(&m.text)).map(|m| m.visible.clone());
        if back.is_some() {
            q.messages.pop();
        }
        drop(q);
        match back {
            // An answer is not a message to edit: its questions are open again, as they were answered.
            Some(text) if t.was.questions.reopen(&text) => {
                let id = text.strip_prefix("Reply to ").and_then(|t| t.split(':').next()).map(str::to_string);
                self.input.sync_asks(t.was.questions.snapshot());
                self.input.open_card(id.as_deref());
            }
            Some(text) => self.input.put(&text),
            None => self.input.flash("The model has read it already", tui::READ_ALREADY_FOR, Instant::now()),
        }
    }

    /// Take the session back from a turn that has ended. False when the worker is gone without it.
    fn collect(&mut self) -> bool {
        let Some(t) = &self.turn else { return true };
        match t.done.try_recv() {
            Ok(ended) => {
                self.finished(ended);
                true
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => false,
        }
    }

    fn finished(&mut self, ended: Turned) {
        self.turn = None;
        crate::herdr::done();
        self.input.busy = false;
        self.input.queued.clear();
        self.input.activity.clear();
        self.repl = Some(ended.repl);
        self.status.trigger();
        if !ended.unsent.is_empty() {
            self.input.give_back(&ended.unsent.join("\n\n"));
        }
    }

    /// Stop a running turn and give it time to end, leave the full screen, and write the log to the terminal, then
    /// what the session used and how to come back to it (Python's `Session.run`).
    fn leave(mut self, screen: tui::FullScreen) -> i32 {
        let mut goodbye = None;
        if let Some(t) = self.turn.take() {
            t.shared.cancel();
            // the screen goes, and its stage with it: what it held is printed now, so a turn's end waiting for the
            // slam goes on at once; with no window, a later edit is not held for a screen that will not play it
            self.stage.lock().window = None;
            self.stage.wait(&self.renderer, true);
            match t.done.recv_timeout(STOPPING_FOR) {
                Ok(ended) => self.repl = Some(ended.repl),
                Err(_) => goodbye = Some(render::goodbye_text(&t.was.meta, &t.was.name)),
            }
        }
        self.stage.wait(&self.renderer, true);
        let goodbye = goodbye
            .or_else(|| self.repl.as_ref().map(|r| render::goodbye_text(&r.agent.meta, &r.name())))
            .unwrap_or_default();
        if let Some(r) = &self.repl {
            crate::hooks::session_end(&r.dir, &r.cwd);
        }
        drop(screen);
        let mut out = std::io::stdout();
        let _ = out.write_all(self.log.scrollback(tui::SCROLLBACK_LINES).as_bytes());
        let _ = writeln!(out, "\x1b[2m{}\x1b[0m", render::clean(&goodbye));
        let _ = out.flush();
        0
    }
}

#[derive(PartialEq)]
enum Flow {
    Go,
    Quit,
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn long_turn_notifications_follow_the_current_preference_and_platform() {
        assert_eq!(turn_alert(29.999, "done", None, true), None);
        assert_eq!(turn_alert(30.0, "done", None, true), Some(Alert::Bell));
        assert_eq!(turn_alert(30.0, "error", Some("bell"), false), Some(Alert::Bell));
        assert_eq!(turn_alert(60.0, "done", Some("off"), true), None);
        assert_eq!(turn_alert(60.0, "done", Some("system"), false), Some(Alert::Bell));
        for (status, message) in
            [("replied", "Turn finished"), ("done", "Turn finished"), ("error", "Turn ended: error")]
        {
            assert_eq!(turn_alert(30.0, status, Some("system"), true), Some(Alert::System(message.into())));
        }
    }

    #[test]
    fn returning_the_session_while_waiting_for_a_key_clears_busy_input_immediately() {
        let d = tempfile::tempdir().unwrap();
        let session = d.path().join("session");
        std::fs::create_dir(&session).unwrap();
        crate::util::write_json(&session.join("config.json"), &json!({"workdir":d.path(),"auth":"none"})).unwrap();
        let repl = Repl::open(&session, d.path()).unwrap();
        let mut live = Live {
            log: Arc::default(),
            renderer: repl.renderer.clone(),
            queued: repl.queued.clone(),
            stage: repl.stage.clone(),
            repl: None,
            input: tui::Input::new(vec![]),
            turn: None,
            status: Default::default(),
        };
        live.input.busy = true;
        live.input.queued.push("previously queued".into());
        live.finished(Turned { repl, unsent: vec![] });
        assert_eq!(live.input.handle(tui::Key::CtrlD, Instant::now()), tui::Outcome::Quit);
        assert!(live.input.queued.is_empty());
    }

    #[test]
    fn a_delivered_command_output_takes_no_typed_message_from_the_queue() {
        // a `!command`'s output is delivered while a message typed after it waits: the message stays in sight, so
        // it can still be taken back
        let mut q = Queue { messages: vec![Message::plain("DO_NOT_RUN")], open: true };
        q.delivered("I ran this command myself:\n$ true\n\n[exit 0]");
        assert_eq!(q.visible(), ["DO_NOT_RUN"]);
        q.delivered("DO_NOT_RUN");
        assert!(q.messages.is_empty());
    }

    fn staged(window: f64) -> (Staging, Arc<Mutex<Renderer>>, Buf) {
        let buf = Buf::default();
        let mut r = Renderer::new(Box::new(buf.clone()), false);
        r.live = true; // as on the full screen, which has the stage
        let stage = Staging::default();
        stage.stage.lock().unwrap().window = Some(window);
        (stage, Arc::new(Mutex::new(r)), buf)
    }

    /// A writer that panics on its first write, as a bug in printing would.
    struct Boom(Arc<std::sync::atomic::AtomicBool>, Buf);

    impl Write for Boom {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            assert!(self.0.swap(true, std::sync::atomic::Ordering::SeqCst), "a bug in printing");
            self.1.write(b)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_panic_while_the_stage_is_held_leaves_it_usable() {
        // a bug on the worker while it holds the stage (in `hold`) must not stop the screen's next frame, nor the
        // next turn's stage
        let (stage, renderer, _) = staged(10_000.0);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = stage.stage.lock().unwrap();
            panic!("a bug while the stage is held");
        }));
        assert!(stage.stage.is_poisoned());
        let edit = json!({"when": "mid-turn", "tokens_before": 7_800, "tokens_after_est": 1_560});
        assert!(stage.hold("transcript_edit", &edit));
        assert!(stage.tick(&renderer));
        stage.wait(&renderer, true);
        assert!(stage.stage.lock().unwrap_or_else(std::sync::PoisonError::into_inner).slam.is_none());
    }

    #[test]
    fn a_bug_in_printing_what_the_stage_held_does_not_take_the_screen_down() {
        // the screen thread prints what the stage held once the slam has played: a panic there is reported, the
        // renderer goes on, and the turn's end does not wait out the stage's longest wait
        let buf = Buf::default();
        let mut r = Renderer::new(Box::new(Boom(Arc::default(), buf.clone())), false);
        r.live = true;
        let renderer = Arc::new(Mutex::new(r));
        let stage = Arc::new(Staging::default());
        let start = meter::mono() - meter::TOTAL / meter::FPS - 1.0;
        stage.stage.lock().unwrap().slam = Some(Arc::new(meter::Slam::new(0.5, 0.2, "", Some(start), false)));
        stage.stage.lock().unwrap().held.push(("compaction".into(), json!({})));
        let waiting = {
            let (stage, renderer) = (stage.clone(), renderer.clone());
            std::thread::spawn(move || {
                let t0 = Instant::now();
                stage.wait(&renderer, false);
                t0.elapsed()
            })
        };
        std::thread::sleep(Duration::from_millis(200)); // the turn's end waits for the stage
        assert!(!tick_stage(&stage, &renderer, || vec!["where it went wrong".into()]));
        assert!(!renderer.is_poisoned());
        assert!(waiting.join().unwrap() < Duration::from_secs(2));
        assert!(text(&buf).contains("where it went wrong"), "{:?}", text(&buf));
    }

    #[test]
    fn a_bug_in_printing_one_held_event_still_prints_the_rest() {
        // the stage holds a turn's events while the slam plays; one that fails to print must not take the ones after
        // it along: a reply's text, and the `tool_end` that ends the activity line's "Running"
        let (armed, buf) = (Arc::new(std::sync::atomic::AtomicBool::new(true)), Buf::default());
        let mut r = Renderer::new(Box::new(Boom(armed.clone(), buf.clone())), false);
        r.live = true;
        let args = json!({"command": "sleep 60"});
        r.observe("model_call", &json!({"turn": 1}));
        r.observe("tool_start", &json!({"name": "bash", "args": args, "output": "/nonexistent/t001_c1.txt"}));
        armed.store(false, std::sync::atomic::Ordering::SeqCst); // the next write panics, once
        let renderer = Arc::new(Mutex::new(r));
        let stage = Staging::default();
        let start = meter::mono() - meter::TOTAL / meter::FPS - 1.0;
        stage.lock().slam = Some(Arc::new(meter::Slam::new(0.5, 0.2, "", Some(start), false)));
        stage.lock().held.extend([
            ("compaction".to_string(), json!({})),
            ("tool_end".into(), json!({"name": "bash", "args": args, "result": "a\n[exit 0, 0.0s]"})),
            ("model_call".into(), json!({"turn": 2})),
            ("stream".into(), json!({"event": "response.output_text.delta", "data": {"delta": "marker 4b1e\n"}})),
        ]);
        assert!(!tick_stage(&stage, &renderer, || vec!["where it went wrong".into()]));
        assert!(stage.lock().held.is_empty());
        let printed = text(&buf);
        assert!(printed.contains("where it went wrong") && printed.contains("marker 4b1e"), "{printed:?}");
        let now = crate::util::now();
        let mut r = renderer.lock().unwrap();
        assert!(r.running(now).is_none(), "{:?}", r.doing(now));
    }

    #[test]
    fn a_turn_that_ends_in_a_bug_cuts_the_stage_and_prints_its_line_first() {
        // as when a turn fails (Python's `wait_stage(cut=True)`): the stage's line, then what went wrong
        let (stage, renderer, buf) = staged(10_000.0);
        let edit = json!({"when": "mid-turn", "tokens_before": 7_800, "tokens_after_est": 1_560});
        assert!(stage.hold("transcript_edit", &edit));
        stopped_unexpectedly(&renderer, &stage, vec!["where it went wrong".into()]);
        assert!(stage.stage.lock().unwrap().slam.is_none());
        let printed = text(&buf);
        let at = |what: &str| printed.find(what);
        let (edit, error, stopped) =
            (at("The model edited its own context"), at("where it went wrong"), at("the turn stopped unexpectedly"));
        assert!(edit.is_some() && edit < error && error < stopped, "{printed}");
    }

    fn text(buf: &Buf) -> String {
        String::from_utf8(buf.0.lock().unwrap().clone()).unwrap()
    }

    // tests/test_context_window.py: test_a_context_edit_plays_the_slam_and_the_bar_shows_the_estimate
    #[test]
    fn a_context_edit_plays_the_slam_and_holds_what_comes_after_it() {
        let (stage, renderer, buf) = staged(10_000.0);
        let edit = json!({"when": "mid-turn", "before": 60, "after": 20, "bytes_before": 200_000, "bytes_after": 40_000,
            "tokens_before": 7_800, "tokens_after_est": 1_560});
        assert!(stage.hold("transcript_edit", &edit));
        let slam = stage.stage.lock().unwrap().slam.clone().unwrap();
        assert_eq!(slam.edge(0.0), 78.0);
        let line: String = slam.line(&meter::DARK).iter().map(|c| c.ch).collect();
        assert_eq!(line, " ◆ The model edited its own context · 7.8K → ≈1.6K tokens (-80%)");
        assert!((stage.stage.lock().unwrap().estimate.unwrap() - 0.156).abs() < 1e-9);
        // held behind the stage
        assert!(stage.hold("compaction", &json!({})));
        // still playing; a second edit meanwhile only moves the bar, and waits its turn
        assert!(stage.tick(&renderer) && text(&buf).is_empty());
        let second = json!({"when": "mid-turn", "tokens_before": 1_560, "tokens_after_est": 3_000});
        assert!(stage.hold("transcript_edit", &second));
        assert!((stage.stage.lock().unwrap().estimate.unwrap() - 0.3).abs() < 1e-9);
        stage.wait(&renderer, true); // the turn was stopped: cut short
        assert!(stage.stage.lock().unwrap().slam.is_none());
        let printed = text(&buf);
        let first = printed.find("The model edited its own context · 7.8K").unwrap();
        let (compacting, last) = (printed.find("Context compacted").unwrap(), printed.rfind("1.6K → ≈3.0K").unwrap());
        assert!(first < compacting && compacting < last, "{printed}");
        assert!(!stage.hold("compaction", &json!({}))); // the stage is down: on to the renderer
    }

    #[test]
    fn the_stage_closes_once_the_slam_has_played() {
        let (stage, renderer, buf) = staged(10_000.0);
        let start = meter::mono() - meter::TOTAL / meter::FPS;
        stage.stage.lock().unwrap().slam = Some(Arc::new(meter::Slam::new(0.5, 0.2, "", Some(start), false)));
        assert!(stage.hold("compaction", &json!({})));
        assert!(!stage.tick(&renderer));
        assert!(text(&buf).contains("Context compacted"));
        stage.wait(&renderer, false); // nothing to wait for
    }

    // test_a_context_edit_that_adds_images_moves_the_bar_by_tokens_not_bytes, and
    // test_a_model_viewing_images_shows_a_view_line_not_the_context_edit_stage
    #[test]
    fn a_small_move_or_a_viewed_image_plays_no_stage_but_moves_the_bar() {
        let (stage, _, _) = staged(1_000_000.0);
        let images = json!({"when": "mid-turn", "before": 11, "after": 11, "bytes_before": 13_317,
            "bytes_after": 1_248_446, "tokens_before": 5_232, "tokens_after_est": 8_280, "images_before": 0,
            "images_after": 2});
        assert!(!stage.hold("transcript_edit", &images)); // too small a move to play the stage
        assert!((stage.stage.lock().unwrap().estimate.unwrap() - 0.00828).abs() < 1e-12);
        let (stage, _, _) = staged(100_000.0);
        let viewed = json!({"when": "mid-turn", "before": 11, "after": 11, "tokens_before": 5_232,
            "tokens_after_est": 22_000, "images_before": 0, "images_after": 2,
            "viewed": [{"kb": 420, "w": 1400, "h": 954}, {"kb": 400, "w": 1400, "h": 954}]});
        assert!(!stage.hold("transcript_edit", &viewed));
        assert!((stage.stage.lock().unwrap().estimate.unwrap() - 0.22).abs() < 1e-12);
        // off the full screen (no window), or before a request reported usage: no stage
        let edit = json!({"when": "between turns", "tokens_before": 7_800, "tokens_after_est": 1_560});
        assert!(!Staging::default().hold("transcript_edit", &edit));
        assert!(!stage.hold("transcript_edit", &json!({"tokens_before": null, "tokens_after_est": 1_560})));
    }

    #[test]
    fn a_long_command_and_its_output_fit_the_screen() {
        let buf = Buf::default();
        let mut r = Renderer::new(Box::new(buf.clone()), false);
        r.width = Some(40);
        let dir = tempfile::tempdir().unwrap();
        let command = format!("printf '%0120d' 0; echo ENDS # {}", "x".repeat(30));
        let told = run_shell(&Mutex::new(r), &command, dir.path(), None, 40000).unwrap();
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let rows: Vec<&str> = text.lines().collect();
        assert!(rows.iter().all(|l| l.width() <= 40), "{rows:#?}");
        assert!(rows.iter().any(|l| l.contains(&"x".repeat(30))), "the command wraps, not cut: {rows:#?}");
        assert!(rows.iter().any(|l| l.starts_with("      000") && l.ends_with('…')), "{rows:#?}");
        assert!(told.contains("ENDS"), "the model still gets all of it: {told}");
    }
}
