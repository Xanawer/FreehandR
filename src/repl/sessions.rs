//! Session navigation and editing, on the same screen and in the selected folder.
use super::Repl;
use crate::runtime::auth;
use crate::session::{self, Info};
use crate::tui::{self, Choice, Choices, Key};
use crate::util;
use serde_json::Value;
use std::path::{Path, PathBuf};

fn short(path: &Path) -> String {
    tui::short_place(&path.to_string_lossy(), util::home_dir().to_str(), 0)
}

fn row(info: &Info, folders: bool) -> (String, String) {
    let m = &info.meta;
    let mut detail = String::new();
    let mut title = if info.title.is_empty() { "(no title)".into() } else { info.title.clone() };
    if folders {
        let place = info.cwd().unwrap_or_else(|| "?".into());
        let path = short(Path::new(&place));
        let n = path.chars().count();
        let path = if n <= 40 { path } else { format!("…{}", path.chars().skip(n - 39).collect::<String>()) };
        detail += &format!("{path} · ");
        title = tui::fit(&title, 44);
    }
    let calls = info.turns;
    detail += &format!("{} · {calls} call{}", tui::ago(info.updated), if calls == 1 { "" } else { "s" });
    let cost = m.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
    if m.get("cost_known") != Some(&Value::Bool(false)) && cost >= 0.01 {
        let approx = if m.get("auth").and_then(Value::as_str) == Some("chatgpt") { "≈" } else { "" };
        detail += &format!(" · {approx}\x24{cost:.2}");
    }
    (title, detail)
}

impl Repl {
    pub(super) fn session_picker(&mut self) {
        let Some(log) = self.log.clone() else { return };
        let mut all = false;
        loop {
            let mut found = if all { session::all_sessions() } else { session::for_cwd(&self.cwd, true) };
            found.retain(|s| s.path != self.dir);
            if !all && found.is_empty() && !session::all_sessions().iter().any(|s| s.path != self.dir) {
                return self.report("No earlier sessions.", "dim");
            }
            let folders = if all { "this folder" } else { "every folder" };
            let keys = format!("ctrl+a {folders} · ctrl+r rename · ctrl+d delete");
            let title = if all { "Resume a session · every folder" } else { "Resume a session" };
            let help = if found.is_empty() { "None in this folder: ctrl+a shows every folder's." } else { "" };
            let rows = found.iter().map(|s| row(s, all)).collect();
            let choice = Choices::new(title, rows)
                .subtitle(help)
                .actions(&[Key::Home, Key::History, Key::CtrlD], &keys)
                .choose(&log);
            match choice {
                Choice::Action(Key::Home, _) => all = !all,
                Choice::Action(Key::History, Some(i)) => {
                    let item = &found[i];
                    if let Some(title) = tui::ask(&log, "Rename the session", "", &item.title, false) {
                        if let Err(e) = session::set_title(&item.path, &title) {
                            self.report(&e.to_string(), "err")
                        }
                    }
                }
                Choice::Action(Key::CtrlD, Some(i)) => {
                    let item = &found[i];
                    let title = if item.title.is_empty() { item.id() } else { item.title.clone() };
                    let trash = short(&auth::home().join("trash"));
                    let rows = vec![
                        ("No, keep it".into(), "".into()),
                        ("Yes, delete it".into(), format!("moved to {trash}, from where it can come back")),
                    ];
                    let question = format!("Delete “{}”?", tui::fit(&title, 50));
                    if Choices::new(&question, rows).fixed().pick(&log) == Some(1) {
                        if let Err(e) = session::trash(&item.path) {
                            self.report(&format!("Not deleted: {e}"), "err")
                        }
                    }
                }
                Choice::Action(_, _) => {}
                Choice::Row(i) => {
                    self.switch_to(found[i].path.clone());
                    return;
                }
                _ => return,
            }
        }
    }

    pub(super) fn switch_to(&mut self, dir: PathBuf) -> bool {
        let folder = session::info(&dir)
            .and_then(|s| s.cwd())
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
            .unwrap_or_else(|| self.cwd.clone());
        let moved = folder != self.cwd;
        let mut new =
            match Repl::open_with(&dir, &folder, self.renderer.clone(), self.queued.clone(), self.stage.clone()) {
                Ok(repl) => repl,
                Err(e) => {
                    self.report(&e, "err");
                    return false;
                }
            };
        crate::hooks::session_end(&self.dir, &self.cwd);
        if let Some(log) = self.log.take() {
            new.on_screen(log);
        }
        new.overrides = std::mem::take(&mut self.overrides);
        *self = new;
        *self.stage.lock() = super::Stage::default();
        super::watch_interrupts(&self.agent.shared);
        self.draw_conversation(true, false, true);
        // A Herdr pane reopens the session on screen, not the one left.
        if self.log.is_some() {
            crate::herdr::begin(&self.dir);
        }
        if moved {
            let text = format!("This session works in {}: commands and @ files are from there now.", short(&self.cwd));
            self.report(&text, "dim");
        }
        true
    }

    pub(super) fn new_session(&mut self) {
        let mut overrides = self.overrides.clone();
        if let Some(setting) = self.agent.cfg.get("project_instructions") {
            overrides.insert("project_instructions".into(), setting.clone());
        }
        match session::create(Some(&self.cwd), true, &overrides, true) {
            Ok(d) => {
                if self.switch_to(d) {
                    self.report(&format!("New session {}", self.name()), "dim")
                }
            }
            Err(e) => self.report(&e.to_string(), "err"),
        }
    }

    pub(super) fn fork(&mut self) {
        let _lock = match self.agent.session_lock() {
            Ok(lock) => lock,
            Err(e) => return self.report(&e.to_string(), "err"),
        };
        self.catch_up();
        if self.agent.items.is_empty() {
            return self.report("Nothing to fork yet: send a message first.", "dim");
        }
        let before = self.name();
        let dir = match session::fork_at(&self.dir, self.agent.items.clone(), None, None) {
            Ok(dir) => dir,
            Err(e) => return self.report(&e, "err"),
        };
        if self.switch_to(dir) {
            self.report(
                &format!(
                    "Forked into {}; the conversation goes on here. {before} is kept as it was: \
                /resume or freehand --resume {before}.",
                    self.name()
                ),
                "dim",
            );
        }
    }
}
