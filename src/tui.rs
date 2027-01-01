//! The live bottom of the interactive screen: the input between two rules, then either a footer (the model, the
//! context and the cost) or the shortcuts (`?`); while the model works, the queued messages above it. In a terminal
//! the session runs on one fixed full screen, as the Python Freehand's does: what it prints goes to a `ScreenLog`
//! shown above the input, and the input stays live during turns. Otherwise the input is drawn in place below what
//! was printed. Also the arrow-key picker that `/model` and Alt-P open.
//!
//! The editing rules (`Input`, `Picker`) and the drawing (`input_frame`, `picker_frame`, `compose`) are pure, so the
//! tests run without a terminal; `Screen` and `FullScreen` are the parts that talk to one.

use crate::meter;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::{cursor, queue, terminal};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub mod appearance;
mod ask;
mod color;
mod drafts;
mod modal;
mod reader;
mod vim;
pub use modal::{ask, wait, Choice, Choices};

pub const SHORTCUTS: &[(&str, &str)] = &[
    ("/", "commands"),
    ("@", "mention a file"),
    ("!", "shell command"),
    ("enter", "send"),
    ("alt+enter", "new line"),
    ("↑ ↓", "history"),
    ("ctrl+r", "search history"),
    ("ctrl+g", "edit in $EDITOR"),
    ("alt+p", "switch model"),
    ("esc", "stop the model"),
    ("esc esc", "rewind, or clear"),
    ("ctrl+o", "command output"),
    ("ctrl+v", "paste an image"),
    ("pgup pgdn", "scroll"),
    ("ctrl+f", "search"),
    ("alt+↑ ↓", "your messages"),
    ("ctrl+l", "redraw"),
    ("ctrl+d", "quit"),
];
const PLACEHOLDER: &str = "Ask anything · / commands · @ files";
const AGAIN: &str = "Press Ctrl-C again to quit";
const AGAIN_FOR: Duration = Duration::from_millis(1500);
// while the model works (Python's InputArea)
const BUSY_PLACEHOLDER: &str = "Write to the model; it reads this before its next step";
const BUSY_HINT: &str = "enter queues a message";
const MODEL_LATER: &str = "Alt-P switches the model once it is done (esc stops it)";
const STILL_WORKING: &str = "The model is working: Esc stops the turn; Ctrl-D again stops it and quits";
const CTRL_D_AGAIN: Duration = Duration::from_secs(3);
/// How long "The model has read it already" stays, when ↑ comes too late to take a queued message back.
pub const READ_ALREADY_FOR: Duration = Duration::from_secs(2);
const PICKER_ROWS: usize = 10;
const MENU_ROWS: usize = 8;
/// Commands that are nothing without what follows them: Enter in the menu writes them and waits for the rest.
const NEEDS_ARG: &[&str] = &["/rename"];

#[derive(Debug, Clone, PartialEq)]
pub enum Key {
    Mouse(event::MouseEvent),
    Find,
    Expand,
    PageUp,
    PageDown,
    PreviousMessage,
    NextMessage,
    Char(char),
    Enter,
    NewLine,
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    Up,
    Down,
    WordBack,
    ToStart,
    ToEnd,
    Esc,
    CtrlC,
    CtrlD,
    Redraw,
    Model,
    Paste(String),
    Clipboard,
    History,
    Editor,
    Suspend,
    CtrlX,
    Tab,
    BackTab,
    F2,
    F3,
}

/// A terminal event as one of the keys above; None for what the input does not use.
pub fn key_of(ev: &Event) -> Option<Key> {
    let k: &KeyEvent = match ev {
        Event::Key(k) if k.kind != KeyEventKind::Release => k,
        Event::Paste(s) => {
            return Some(Key::Paste(if s.as_bytes().contains(&b'\r') {
                s.replace("\r\n", "\n").replace('\r', "\n")
            } else {
                s.clone()
            }));
        }
        Event::Resize(..) => return Some(Key::Redraw),
        Event::Mouse(m) if m.kind != event::MouseEventKind::Moved => return Some(Key::Mouse(*m)),
        _ => return None,
    };
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    Some(match k.code {
        KeyCode::Char(c) if ctrl => match c {
            'c' => Key::CtrlC,
            'd' => Key::CtrlD,
            'a' => Key::Home,
            'e' => Key::End,
            'b' => Key::Left,
            'f' => Key::Find,
            'o' => Key::Expand,
            'v' => Key::Clipboard,
            'r' => Key::History,
            'g' => Key::Editor,
            'z' => Key::Suspend,
            'x' => Key::CtrlX,
            'p' => Key::Up,
            'n' => Key::Down,
            'h' => Key::Backspace,
            'w' => Key::WordBack,
            'u' => Key::ToStart,
            'k' => Key::ToEnd,
            'l' => Key::Redraw,
            'j' => Key::NewLine,
            _ => return None,
        },
        KeyCode::Char('p' | 'P') if alt => Key::Model,
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter if alt || ctrl || k.modifiers.contains(KeyModifiers::SHIFT) => Key::NewLine,
        KeyCode::Enter => Key::Enter,
        KeyCode::Backspace if alt => Key::WordBack,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete => Key::Delete,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Up if ctrl || alt => Key::PreviousMessage,
        KeyCode::Down if ctrl || alt => Key::NextMessage,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Esc => Key::Esc,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::F(2) => Key::F2,
        KeyCode::F(3) => Key::F3,
        _ => return None,
    })
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Edit,
    Submit(String),
    Quit,
    Model,
    /// Ctrl-C or Esc while the model works: stop the turn.
    Stop,
    /// ↑ on an empty input while messages are queued: the last one back into the input, if the model has not read
    /// it.
    TakeBack,
    /// The answers to a request of the model, or None to skip it.
    Answer(String, Option<Vec<String>>),
}

/// The text being written, its history and the state of the keys that act twice (Ctrl-C) or toggle (`?`).
pub struct Input {
    vim: vim::Vim,
    pub text: String,
    /// The cursor, as a byte offset into `text`.
    pub at: usize,
    /// The shortcut list is shown in place of the footer.
    pub help: bool,
    help_page: usize,
    pub height: usize,
    // The input keeps its place while the cursor moves around inside a long draft.
    input_scroll: std::cell::Cell<usize>,
    text_rev: u64,
    wrap_cache: std::cell::RefCell<Option<WrapCache>>,
    pub ctrl_x: bool,
    pub last_esc: Option<Instant>,
    pub history: Vec<String>,
    hist: Option<usize>,
    draft: String,
    last_ctrl_c: Option<Instant>,
    flash: Option<(String, Instant)>,
    /// The slash commands the menu offers: (name, what it does).
    pub commands: Vec<(String, String)>,
    pub drafts: crate::inputs::Drafts,
    pub image_limit: usize,
    history_home: Option<std::path::PathBuf>,
    files: Option<crate::inputs::FileIndex>,
    paths: Vec<(String, String)>,
    last_at: Option<String>,
    /// The marked row of the menu.
    pub menu_at: usize,
    /// Esc closed the menu; typing opens it again.
    menu_closed: bool,
    /// The model is working: Enter queues, Ctrl-C and Esc stop it (set by the session).
    pub busy: bool,
    /// The messages waiting for the model's next step, oldest first (set by the session).
    pub queued: Vec<String>,
    /// What the model is doing, the lines above the queued messages while it works (set by the session).
    pub activity: Vec<String>,
    /// The context edit playing on the stage between the activity line and the input (set by the session).
    pub slam: Option<Arc<meter::Slam>>,
    /// The footer's bar: one of `meter::KINDS` (Python's `context_bar` setting).
    pub bar_kind: &'static str,
    last_ctrl_d: Option<Instant>,
    find: Option<Box<navigation::Find>>,
    /// The model's open questions (set by the session), the one with the keys, and one left with answers in it.
    asks: Vec<serde_json::Value>,
    card: Option<ask::Card>,
    kept_card: Option<ask::Card>,
    answer_shortcut: ask::Shortcut,
    typed_at: Option<Instant>,
    card_layout: std::cell::RefCell<ask::Layout>,
    /// What the person's status-line command printed, above the footer (set by the session).
    pub status_line: Option<String>,
}

impl Input {
    pub fn new(history: Vec<String>) -> Input {
        Input {
            vim: vim::Vim::default(),
            text: String::new(),
            at: 0,
            help: false,
            help_page: 0,
            height: 24,
            input_scroll: std::cell::Cell::new(0),
            text_rev: 0,
            wrap_cache: std::cell::RefCell::new(None),
            ctrl_x: false,
            last_esc: None,
            history,
            hist: None,
            draft: String::new(),
            last_ctrl_c: None,
            flash: None,
            commands: vec![],
            drafts: crate::inputs::Drafts::default(),
            image_limit: 4_000_000,
            history_home: None,
            files: None,
            paths: vec![],
            last_at: None,
            menu_at: 0,
            menu_closed: false,
            busy: false,
            queued: vec![],
            activity: vec![],
            slam: None,
            bar_kind: "wide",
            last_ctrl_d: None,
            find: None,
            asks: vec![],
            card: None,
            kept_card: None,
            answer_shortcut: ask::Shortcut::Function(2),
            typed_at: None,
            card_layout: Default::default(),
            status_line: None,
        }
    }

    /// A short note in the footer, in place of the hint, for *seconds* (Python's `InputArea.flash`).
    pub fn flash(&mut self, text: &str, seconds: Duration, now: Instant) {
        self.flash = Some((text.to_string(), now + seconds));
    }

    pub fn rewind_key(&mut self, key: &Key, now: Instant) -> bool {
        if key == &Key::Esc
            && (!self.vim.on || self.vim.normal)
            && !self.busy
            && !self.help
            && self.text.is_empty()
            && !self.menu_visible()
            && self.last_esc.is_some_and(|at| now.duration_since(at) < Duration::from_secs(1))
        {
            self.last_esc = None;
            self.flash = None;
            return true;
        }
        if !matches!(key, Key::Esc | Key::Redraw | Key::Mouse(_)) {
            self.last_esc = None
        }
        false
    }

    /// *text* in the input with the cursor at its end: a queued message taken back, a command to run later.
    pub fn put(&mut self, text: &str) {
        self.last_esc = None;
        self.set(text.to_string());
        self.hist = None;
        self.menu_at = 0;
        self.menu_closed = false;
        self.refresh_files();
    }

    /// Messages the model did not get, back in the input before what is being typed, the cursor after them
    /// (Python's `InputArea.give_back`).
    pub fn give_back(&mut self, text: &str) {
        if !self.text.trim().is_empty() {
            self.text = format!("{text}\n\n{}", self.text);
        } else {
            self.text = text.to_string();
        }
        self.text_rev = self.text_rev.wrapping_add(1);
        self.at = text.len();
        self.hist = None;
        self.menu_at = 0;
        self.menu_closed = false;
        self.refresh_files();
    }

    pub fn with_commands(mut self, commands: &[(&str, &str)]) -> Input {
        self.commands = commands.iter().map(|(c, about)| (c.to_string(), about.to_string())).collect();
        self
    }

    pub fn project(cwd: &std::path::Path, commands: &[(&str, &str)], limit: usize) -> Self {
        let home = crate::runtime::auth::home();
        let saved = crate::inputs::history(&home, cwd);
        let mut input = Input::new(saved).with_commands(commands).with_files(cwd);
        input.history_home = Some(home);
        input.image_limit = limit;
        input
    }

    /// Folders added for @ completion, the session's own first.
    pub fn add_roots(&mut self, roots: Vec<std::path::PathBuf>) {
        if let Some(files) = &mut self.files {
            files.add_roots(roots.into_iter().skip(1));
        }
    }

    pub fn with_files(mut self, root: &std::path::Path) -> Self {
        self.files = Some(crate::inputs::FileIndex::new(root));
        self
    }

    pub(crate) fn prewarm_files(&mut self) {
        if let Some(files) = &mut self.files {
            files.prewarm();
        }
    }

    fn word(&self) -> &str {
        self.text[..self.at].rsplit(char::is_whitespace).next().unwrap_or_default()
    }

    fn refresh_files(&mut self) {
        if let Some(query) = self.word().strip_prefix('@') {
            if self.last_at.as_deref() == Some(query) {
                return;
            }
            let query = query.to_string();
            self.paths = self.files.as_mut().map_or_else(Vec::new, |index| index.matches(&query));
            self.last_at = Some(query);
        } else {
            self.paths.clear();
            self.last_at = None;
        }
    }

    fn entries(&self) -> &[(String, String)] {
        if self.paths.is_empty() {
            &self.commands
        } else {
            &self.paths
        }
    }

    /// The commands that match what is typed before the cursor, as indexes into `commands`: those that start with
    /// it, then those that have it inside (tui.py's _suggest).
    pub fn menu(&self) -> Vec<usize> {
        if !self.paths.is_empty() {
            return (0..self.paths.len()).collect();
        }
        let before = &self.text[..self.at];
        if !before.starts_with('/') || before.contains(char::is_whitespace) {
            return vec![];
        }
        let starts: Vec<usize> = (0..self.commands.len()).filter(|&i| self.commands[i].0.starts_with(before)).collect();
        let inside = (0..self.commands.len()).filter(|&i| {
            before.len() > 1
                && self.commands[i].0[1..].contains(&before[1..])
                && !self.commands[i].0.starts_with(before)
        });
        starts.into_iter().chain(inside).collect()
    }

    fn has_menu_match(&self) -> bool {
        if !self.paths.is_empty() {
            return true;
        }
        let before = &self.text[..self.at];
        if !before.starts_with('/') || before.contains(char::is_whitespace) {
            return false;
        }
        self.commands
            .iter()
            .any(|(cmd, _)| cmd.starts_with(before) || (before.len() > 1 && cmd[1..].contains(&before[1..])))
    }

    pub fn menu_visible(&self) -> bool {
        self.find.is_none() && !self.vim.normal && !self.menu_closed && self.has_menu_match()
    }

    /// The marked command in place of what was typed before the cursor.
    fn accept_menu(&mut self) -> String {
        let menu = self.menu();
        let command = self.entries()[menu[self.menu_at.min(menu.len() - 1)]].0.clone();
        if !self.paths.is_empty() {
            let dir = command.ends_with('/');
            let start = self.at - self.word().len();
            let insert = format!("@{command}{}", if dir { "" } else { " " });
            self.text.replace_range(start..self.at, &insert);
            self.text_rev = self.text_rev.wrapping_add(1);
            self.at = start + insert.len();
            self.menu_at = 0;
            self.menu_closed = !dir;
            self.refresh_files();
            return insert;
        }
        self.text = command.clone() + &self.text[self.at..];
        self.text_rev = self.text_rev.wrapping_add(1);
        self.at = command.len();
        self.menu_closed = true;
        command
    }

    /// A short note in the footer, in place of the hint, until *until*.
    pub fn flash_text(&self, now: Instant) -> Option<&str> {
        self.flash.as_ref().filter(|(_, until)| now < *until).map(|(t, _)| t.as_str())
    }

    /// How long until the screen must change without a key: the flash goes away.
    pub fn next_wake(&self, now: Instant) -> Option<Duration> {
        self.flash.as_ref().filter(|(_, until)| now < *until).map(|(_, until)| *until - now)
    }

    fn set(&mut self, text: String) {
        self.at = text.len();
        if self.text != text {
            self.text_rev = self.text_rev.wrapping_add(1);
        }
        self.text = text;
    }

    fn prev_char(&self) -> usize {
        self.text[..self.at].char_indices().next_back().map(|(i, _)| i).unwrap_or(0)
    }

    fn next_char(&self) -> usize {
        self.text[self.at..].chars().next().map(|c| self.at + c.len_utf8()).unwrap_or(self.at)
    }

    fn line_start(&self) -> usize {
        self.text[..self.at].rfind('\n').map(|i| i + 1).unwrap_or(0)
    }

    fn line_end(&self) -> usize {
        self.text[self.at..].find('\n').map(|i| self.at + i).unwrap_or(self.text.len())
    }

    /// Up and Down move between the lines of a message of several lines; past its first or last line they go
    /// through the history.
    fn vertical(&mut self, up: bool) -> bool {
        let start = self.line_start();
        let column = self.text[start..self.at].chars().count();
        let target = if up {
            if start == 0 {
                return false;
            }
            self.text[..start - 1].rfind('\n').map(|i| i + 1).unwrap_or(0)
        } else {
            let end = self.line_end();
            if end == self.text.len() {
                return false;
            }
            end + 1
        };
        let line_end = self.text[target..].find('\n').map(|i| target + i).unwrap_or(self.text.len());
        self.at = self.text[target..line_end].char_indices().nth(column).map(|(i, _)| target + i).unwrap_or(line_end);
        true
    }

    fn history_step(&mut self, back: bool) {
        match (self.hist, back) {
            (None, true) if !self.history.is_empty() => {
                self.draft = std::mem::take(&mut self.text);
                self.hist = Some(self.history.len() - 1);
            }
            (Some(i), true) if i > 0 => self.hist = Some(i - 1),
            (Some(i), false) if i + 1 < self.history.len() => self.hist = Some(i + 1),
            (Some(_), false) => {
                self.hist = None;
                let draft = std::mem::take(&mut self.draft);
                self.set(draft);
                return;
            }
            _ => return,
        }
        let entry = self.history[self.hist.unwrap()].clone();
        self.set(entry);
    }

    pub fn handle(&mut self, key: Key, now: Instant) -> Outcome {
        if self.vi_handle(&key) {
            return Outcome::Edit;
        }
        if self.menu_visible() {
            let rows = self.menu().len();
            match key {
                Key::Up => {
                    self.menu_at = (self.menu_at + rows - 1) % rows;
                    return Outcome::Edit;
                }
                Key::Down => {
                    self.menu_at = (self.menu_at + 1) % rows;
                    return Outcome::Edit;
                }
                Key::Esc => {
                    self.menu_closed = true;
                    return Outcome::Edit;
                }
                Key::Tab => {
                    self.accept_menu();
                    return Outcome::Edit;
                }
                Key::Enter => {
                    let command = self.accept_menu();
                    if command.starts_with('@') {
                        return Outcome::Edit;
                    }
                    if NEEDS_ARG.contains(&command.as_str()) {
                        self.insert(" ");
                        return Outcome::Edit;
                    }
                }
                _ => {}
            }
        }
        let rev = self.text_rev;
        let len = self.text.len();
        let at = self.at;
        let outcome = self.edit(key, now);
        let changed = self.text_rev != rev || self.text.len() != len;
        if changed {
            self.menu_at = 0;
            self.menu_closed = false;
        }
        if changed || self.at != at {
            self.refresh_files();
        }
        outcome
    }

    fn edit(&mut self, key: Key, now: Instant) -> Outcome {
        if key == Key::Char('?') && self.text.is_empty() {
            self.help = !self.help;
            self.help_page = 0;
            return Outcome::Edit;
        }
        if self.help {
            match key {
                Key::PageDown | Key::Down => {
                    self.help_page = self.help_page.saturating_add(1);
                    return Outcome::Edit;
                }
                Key::PageUp | Key::Up => {
                    self.help_page = self.help_page.saturating_sub(1);
                    return Outcome::Edit;
                }
                _ => {}
            }
        }
        if self.busy {
            // as Python's InputArea binds these while the model works
            match key {
                Key::CtrlC => return Outcome::Stop,
                Key::Esc if !self.help => return Outcome::Stop,
                Key::Model => {
                    self.flash(MODEL_LATER, Duration::from_secs(2), now);
                    return Outcome::Edit;
                }
                Key::Up if self.text.is_empty() && !self.queued.is_empty() && !self.help => return Outcome::TakeBack,
                // the first press only says what a second one does; said here, not in the conversation: it is
                // about this key, not about the work
                Key::CtrlD
                    if self.text.is_empty()
                        && !self.last_ctrl_d.is_some_and(|t| now.duration_since(t) <= CTRL_D_AGAIN) =>
                {
                    self.last_ctrl_d = Some(now);
                    self.flash(STILL_WORKING, CTRL_D_AGAIN, now);
                    return Outcome::Edit;
                }
                _ => {}
            }
        }
        if self.help && matches!(key, Key::Esc | Key::CtrlC) {
            self.help = false;
            return Outcome::Edit;
        }
        if key != Key::Redraw {
            self.help = false;
        }
        if key != Key::CtrlC {
            self.flash = None;
        }
        match key {
            Key::CtrlC => {
                if !self.text.is_empty() {
                    self.clear_draft(now);
                } else if self.last_ctrl_c.is_some_and(|t| now.duration_since(t) < AGAIN_FOR) {
                    return Outcome::Quit;
                } else {
                    self.last_ctrl_c = Some(now);
                    self.flash = Some((AGAIN.into(), now + AGAIN_FOR));
                }
            }
            Key::CtrlD if self.text.is_empty() => return Outcome::Quit,
            Key::CtrlD | Key::Delete => {
                let next = self.next_char();
                self.remove(self.at..next);
            }
            Key::Model => return Outcome::Model,
            Key::Enter if self.text[..self.at].ends_with('\\') => {
                self.remove(self.at - 1..self.at);
                self.insert("\n");
            }
            Key::Enter => {
                let text = std::mem::take(&mut self.text);
                if !text.is_empty() {
                    self.text_rev = self.text_rev.wrapping_add(1);
                }
                self.at = 0;
                self.hist = None;
                self.draft.clear();
                if text.trim().is_empty() {
                    return Outcome::Edit;
                }
                self.vim.submitted();
                self.remember(&text, now);
                return Outcome::Submit(text);
            }
            Key::NewLine => self.insert("\n"),
            Key::Char(c) => self.insert(c.encode_utf8(&mut [0; 4])),
            Key::Paste(s) => {
                if let Some(index) = &self.files {
                    match self.drafts.paste(&s, index.root(), self.image_limit) {
                        Ok(text) => self.insert(&text),
                        Err(e) => {
                            self.insert(&s);
                            self.flash(&e, Duration::from_secs(3), now);
                        }
                    }
                } else {
                    self.insert(&s);
                }
            }
            Key::Clipboard if self.files.is_some() => match self.drafts.clipboard(self.image_limit, false) {
                Ok(text) => self.insert(&text),
                Err(e) => self.flash(&e, Duration::from_secs(3), now),
            },
            Key::Clipboard
            | Key::History
            | Key::Editor
            | Key::Suspend
            | Key::CtrlX
            | Key::BackTab
            | Key::F2
            | Key::F3 => {}
            Key::Backspace => {
                let prev = self.prev_char();
                self.remove(prev..self.at);
            }
            Key::WordBack => {
                let head = &self.text[..self.at];
                let kept = head.trim_end_matches(|c: char| c.is_whitespace());
                let start =
                    kept.char_indices().rfind(|(_, c)| c.is_whitespace()).map(|(i, c)| i + c.len_utf8()).unwrap_or(0);
                self.remove(start..self.at);
            }
            Key::ToStart => {
                let start = self.line_start();
                self.remove(start..self.at);
            }
            Key::ToEnd => {
                let end = self.line_end();
                self.remove(self.at..end);
            }
            Key::Left => self.at = self.prev_char(),
            Key::Right => self.at = self.next_char(),
            Key::Home => self.at = self.line_start(),
            Key::End => self.at = self.line_end(),
            Key::Up => {
                if !self.vertical(true) {
                    self.history_step(true);
                }
            }
            Key::Down => {
                if !self.vertical(false) {
                    self.history_step(false);
                }
            }
            Key::PageUp | Key::PageDown | Key::PreviousMessage | Key::NextMessage => {}
            Key::Find => self.flash("Search works on the full screen", Duration::from_secs(2), now),
            Key::Esc => {
                if self.last_esc.is_some_and(|at| now.duration_since(at) < Duration::from_secs(1))
                    && !self.text.is_empty()
                {
                    self.last_esc = None;
                    self.clear_draft(now);
                } else {
                    self.last_esc = Some(now);
                    let msg = if self.text.is_empty() { "Esc again to rewind" } else { "Esc again to clear the input" };
                    self.flash(msg, Duration::from_secs(1), now);
                }
            }
            Key::Expand | Key::Mouse(_) | Key::Redraw | Key::Tab => {}
        }
        Outcome::Edit
    }

    fn remove(&mut self, range: std::ops::Range<usize>) {
        if !range.is_empty() {
            let range = crate::inputs::span(&self.text, range);
            self.at = range.start;
            self.text.replace_range(range, "");
            self.text_rev = self.text_rev.wrapping_add(1);
        }
    }

    fn insert(&mut self, s: &str) {
        self.at = crate::inputs::span(&self.text, self.at..self.at).start;
        self.text.insert_str(self.at, s);
        self.at += s.len();
        if !s.is_empty() {
            self.text_rev = self.text_rev.wrapping_add(1);
        }
    }
}

/// What to draw: one string per terminal row (with colours), and where the cursor goes (row, column).
#[derive(Debug, PartialEq)]
pub struct Frame {
    pub rows: Vec<String>,
    pub cursor: (usize, usize),
}

/// The footer under the input box, as Python's `InputArea.footer_parts` gives it: the model and its effort, the
/// share of the context window the last request used, and what follows the bar.
#[derive(Clone)]
pub struct Footer {
    pub model: String,
    /// None before the first request.
    pub level: Option<f64>,
    /// Its parts joined by " · ": the cost, when there is one to show.
    pub tail: String,
}

fn paint(code: &str, text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        let role = match code {
            "2" => "dim",
            "36;1" => "accent.bold",
            "36" => "accent",
            "35;1" => "shell.bold",
            "33" => "warn",
            "31" => "err",
            "32" => "ok",
            "3;2" => "dim",
            _ => code,
        };
        let style = crate::theme::sgr(role).unwrap_or(code);
        let italic = if code == "3;2" { "3;" } else { "" };
        format!("\x1b[{italic}{style}m{text}\x1b[0m")
    }
}

fn width_of(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

fn cell(c: char) -> (char, usize) {
    if c.is_control() {
        (' ', 1)
    } else {
        (c, c.width().unwrap_or(0))
    }
}

pub fn ago(ts: f64) -> String {
    match (crate::util::now() - ts).max(0.0) as u64 {
        0..60 => "just now".into(),
        seconds @ 60..3600 => format!("{}m ago", seconds / 60),
        seconds @ 3600..86400 => format!("{}h ago", seconds / 3600),
        86400..172800 => "yesterday".into(),
        seconds @ 172800..2592000 => format!("{}d ago", seconds / 86400),
        _ => chrono::DateTime::from_timestamp(ts as i64, 0)
            .map(|dt| dt.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
            .unwrap_or_default(),
    }
}

/// *s* cut to at most *width* cells, with "…" when something was cut.
pub fn fit(s: &str, width: usize) -> String {
    if s.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        if s.len() <= width {
            return s.to_owned();
        }
        let mut out = String::with_capacity(width + 2);
        if width > 0 {
            out.push_str(&s[..width - 1]);
            out.push('…');
        }
        return out;
    }
    if width_of(s) <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = cell(c).1;
        if used + w + 1 > width {
            break;
        }
        out.push(c);
        used += w;
    }
    if width > 0 {
        out.push('…');
    }
    out
}

/// The text broken into rows of *room* cells, recording each row's starting byte offset and the final column so
/// cursor motion computes `(row, col)` in O(log R) without re-wrapping the draft.
fn wrap_rows(text: &str, room: usize, first_indent: usize) -> (Vec<String>, Vec<usize>, usize) {
    let mut rows = vec![String::new()];
    let mut starts = vec![0usize];
    let mut col = first_indent;
    for (i, c) in text.char_indices() {
        if c == '\n' {
            rows.push(String::new());
            starts.push(i + 1);
            col = 0;
            continue;
        }
        let (shown, w) = cell(c);
        if col > 0 && col + w > room {
            rows.push(String::new());
            starts.push(i);
            col = 0;
        }
        rows.last_mut().unwrap().push(shown);
        col += w;
    }
    // BufferControl reserves space for a cursor after the last character, even on an empty draft.
    if col >= room {
        rows.push(String::new());
        starts.push(text.len());
        col = 0;
    }
    (rows, starts, col)
}

fn cursor_in_wrapped(text: &str, starts: &[usize], last_col: usize, at: usize, first_indent: usize) -> (usize, usize) {
    if at >= text.len() {
        return (starts.len() - 1, last_col);
    }
    let row = starts.partition_point(|&s| s <= at).saturating_sub(1);
    let mut col = if row == 0 { first_indent } else { 0 };
    for c in text[starts[row]..at].chars() {
        col += cell(c).1;
    }
    (row, col)
}

fn wrap(text: &str, at: usize, room: usize, first_indent: usize) -> (Vec<String>, (usize, usize)) {
    let (rows, starts, last_col) = wrap_rows(text, room, first_indent);
    let cursor = cursor_in_wrapped(text, &starts, last_col, at, first_indent);
    (rows, cursor)
}

/// Cells: a context bar shorter than this is a percentage instead (Python's `tui.BAR_MIN`).
const BAR_MIN: usize = 8;

/// The footer's percentage for a share, as Python's `round(level * 100)` gives it: halves to the even neighbour.
fn percent(level: f64) -> i64 {
    (level * 100.0).round_ties_even() as i64
}

/// A run of the footer's text and the terminal code it is painted in ("" for none).
type Piece = (String, String);

fn piece(code: &str, text: impl Into<String>) -> Piece {
    (code.to_string(), text.into())
}

struct WrapCache {
    text_rev: u64,
    empty: bool,
    busy: bool,
    text_len: usize,
    edge_hash: u64,
    room: usize,
    first_indent: usize,
    lines: Vec<String>,
    row_starts: Vec<usize>,
    last_col: usize,
}

fn edge_fingerprint(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.as_bytes().hash(&mut h);
    h.finish()
}

/// *cells* as runs of one colour each, for a row that is cut at its edge piece by piece.
fn cell_pieces(cells: &[meter::Cell]) -> Vec<Piece> {
    let mut out: Vec<Piece> = vec![];
    let mut i = 0;
    while i < cells.len() {
        let head = &cells[i];
        let start = i;
        i += 1;
        while i < cells.len() && cells[i].bold == head.bold && cells[i].fg == head.fg && cells[i].bg == head.bg {
            i += 1;
        }
        let code = head.sgr();
        match out.last_mut() {
            Some((last, text)) if *last == code => {
                for c in &cells[start..i] {
                    text.push(c.ch);
                }
            }
            _ => {
                let mut text = String::with_capacity(i - start);
                for c in &cells[start..i] {
                    text.push(c.ch);
                }
                out.push((code, text));
            }
        }
    }
    out
}

/// The footer row, as Python's `InputArea._footer` lays it out: the model and a hint on the left; the context and
/// the cost on the right. A row too short for all of it first shortens the bar, then gives things up in this
/// order: the bar (a percentage stays), the cost, the hint, the rest of the right side. Something just said (a
/// flash) takes the hint's place and is never given up. While a slam plays the bar is up on the stage, so its place
/// here stays empty. Also where the bar is, (column, cells): where the stage's bar travels from and back to.
fn footer_row(
    footer: &Footer,
    hint: &[Piece],
    keep: bool,
    width: usize,
    kind: &str,
    slam: bool,
) -> (String, (usize, usize)) {
    let parts: Vec<&str> = footer.tail.split(" · ").filter(|t| !t.is_empty()).collect();
    let (cost, rest): (Vec<&str>, Vec<&str>) = parts.iter().partition(|t| t.contains('$'));
    let build = |n: usize, with_cost: bool, with_hint: bool, with_rest: bool| -> (Vec<Piece>, Vec<Piece>, String) {
        let label = match footer.level {
            Some(_) if n > 0 => "context ".to_string(),
            Some(level) => format!("{}% context", percent(level)),
            None => String::new(),
        };
        let mut right: Vec<Piece> = vec![];
        if !label.is_empty() {
            right.push(piece("2", label.clone()));
        }
        if n > 0 {
            let cells = meter::footer(footer.level.unwrap_or(0.0), n, crate::theme::current(), kind);
            if slam {
                right.push(piece("", " ".repeat(cells.len())));
            } else {
                right.extend(cell_pieces(&cells));
            }
        }
        for text in cost.iter().filter(|_| with_cost).chain(rest.iter().filter(|_| with_rest)) {
            let lead = if right.is_empty() { "" } else { "   " };
            right.push(piece("2", format!("{lead}{text}")));
        }
        right.push(piece("", "  "));
        let mut left: Vec<Piece> = vec![piece("2", format!("  {}", footer.model))];
        if with_hint {
            left.push(piece("", "   "));
            left.extend_from_slice(hint);
        }
        (left, right, label)
    };
    let size = |pieces: &[Piece]| pieces.iter().map(|(_, t)| width_of(t)).sum::<usize>();
    let origin = |right: &[Piece], label: &str, n: usize| {
        (width.saturating_sub(size(right)) + width_of(label), if n > 0 { n } else { 12 })
    };
    let nominal = if footer.level.is_some() { meter::bar_width(width, kind) } else { 0 };
    let tries = [
        (true, true, true, true),
        (false, true, true, true),
        (false, false, true, true),
        (false, false, keep, true),
        (false, false, keep, false),
    ];
    let mut label = String::new();
    for (bar, with_cost, with_hint, with_rest) in tries {
        let mut n = if bar { nominal } else { 0 };
        let (mut left, mut right, mut l) = build(n, with_cost, with_hint, with_rest);
        let mut over = (size(&left) + size(&right) + 2) as isize - width as isize;
        if over > 0 && n as isize - over >= BAR_MIN as isize {
            n -= over as usize;
            (left, right, l) = build(n, with_cost, with_hint, with_rest);
            over = 0;
        }
        if over <= 0 {
            let at = origin(&right, &l, n);
            return (footer_line(left, right, width), at);
        }
        label = l;
    }
    // narrower still: what was just said, or the model
    let left = if keep {
        let mut left = vec![piece("", "  ")];
        left.extend_from_slice(hint);
        left
    } else {
        vec![piece("2", format!("  {}", fit(&footer.model, width.saturating_sub(4).max(1))))]
    };
    (footer_line(left, vec![], width), origin(&[], &label, 0))
}

/// The footer's two sides with the room between them, cut at the edge of the row as the full screen cuts it.
fn footer_line(left: Vec<Piece>, right: Vec<Piece>, width: usize) -> String {
    let used: usize = left.iter().chain(&right).map(|(_, t)| width_of(t)).sum();
    let gap: Piece = piece("", " ".repeat(width.saturating_sub(used)));
    let mut out = String::new();
    let mut room = width;
    for (code, text) in left.into_iter().chain([gap]).chain(right) {
        let mut kept = String::new();
        let mut cut = false;
        for c in text.chars() {
            let (c, w) = cell(c);
            if w > room {
                cut = true;
                break;
            }
            kept.push(c);
            room -= w;
        }
        out += &if code.is_empty() { kept } else { paint(&code, &kept) };
        if cut {
            break;
        }
    }
    out
}

/// The shortcuts in as many columns as fit, filled down the columns so related keys stay together.
fn help_rows(width: usize) -> Vec<String> {
    let key_w = SHORTCUTS.iter().map(|(k, _)| width_of(k)).max().unwrap_or(0) + 1;
    let what_w = SHORTCUTS.iter().map(|(_, w)| width_of(w)).max().unwrap_or(0) + 1;
    let cols = (width.saturating_sub(1) / (2 + key_w + what_w)).clamp(1, 3);
    let rows = SHORTCUTS.len().div_ceil(cols);
    (0..rows)
        .map(|r| {
            let mut line = String::new();
            for c in 0..cols {
                if let Some((key, what)) = SHORTCUTS.get(c * rows + r) {
                    line += &format!("  {}", paint("accent", &format!("{key:<key_w$}", key_w = key_w)));
                    line += &paint("2", &format!("{what:<what_w$}", what_w = what_w));
                }
            }
            line
        })
        .collect()
}

/// The commands that match what is typed, the one Enter takes marked; MENU_ROWS at most, scrolled to the mark.
fn menu_rows(input: &Input, width: usize) -> Vec<String> {
    let menu = input.menu();
    let at = input.menu_at.min(menu.len().saturating_sub(1));
    let entries = input.entries();
    let longest = menu.iter().map(|&i| width_of(&entries[i].0)).max().unwrap_or(0);
    let label_w = (longest + 3).min(40).min(width.saturating_sub(4).max(10));
    let start = at.saturating_sub(MENU_ROWS / 2).min(menu.len().saturating_sub(MENU_ROWS));
    let mut rows: Vec<String> = menu
        .iter()
        .enumerate()
        .skip(start)
        .take(MENU_ROWS)
        .map(|(row, &i)| {
            let (name, about) = &entries[i];
            let mut label = fit(&crate::render::clean(name), label_w - 1);
            label.push_str(&" ".repeat(label_w.saturating_sub(width_of(&label))));
            let about = if width >= label_w + 16 { fit(about, width - label_w - 4) } else { String::new() };
            if row == at {
                paint("36", " ❯ ") + &paint("36;1", &label) + &paint("36", &about)
            } else {
                "   ".to_string() + &label + &paint("2", &about)
            }
        })
        .collect();
    if menu.len() > MENU_ROWS {
        rows.push(paint("2", &format!("   {} of {} · ↑↓ for more", at + 1, menu.len())));
    }
    rows
}

fn cached_rule(shell_mode: bool, width: usize) -> String {
    use std::cell::RefCell;
    type RuleKey = (bool, usize, &'static str);
    thread_local! {
        static CACHE: RefCell<Option<(RuleKey, String)>> = const { RefCell::new(None) };
    }
    let key = (shell_mode, width, crate::theme::current().text);
    CACHE.with(|cell| {
        let mut guard = cell.borrow_mut();
        if let Some((k, v)) = guard.as_ref() {
            if *k == key {
                return v.clone();
            }
        }
        let v = paint(if shell_mode { "shell" } else { "rule" }, &"─".repeat(width));
        *guard = Some((key, v.clone()));
        v
    })
}

fn cached_footer_row(
    footer: &Footer,
    hint: &[Piece],
    keep: bool,
    width: usize,
    kind: &'static str,
    slam: bool,
) -> (String, (usize, usize)) {
    use std::cell::RefCell;
    #[derive(PartialEq)]
    struct Key {
        model: String,
        level_bits: Option<u64>,
        tail: String,
        hint: Vec<Piece>,
        keep: bool,
        width: usize,
        kind: &'static str,
        slam: bool,
        palette: &'static str,
    }
    type CachedFooter = (Key, (String, (usize, usize)));
    thread_local! {
        static CACHE: RefCell<Option<CachedFooter>> = const { RefCell::new(None) };
    }
    let level_bits = footer.level.map(f64::to_bits);
    let palette = crate::theme::current().text;
    let hit = CACHE.with(|cell| {
        let guard = cell.borrow();
        guard.as_ref().and_then(|(k, v)| {
            (k.width == width
                && k.keep == keep
                && k.slam == slam
                && k.kind == kind
                && k.palette == palette
                && k.level_bits == level_bits
                && k.model == footer.model
                && k.tail == footer.tail
                && k.hint.as_slice() == hint)
                .then(|| v.clone())
        })
    });
    if let Some(v) = hit {
        return v;
    }
    let out = footer_row(footer, hint, keep, width, kind, slam);
    let key = Key {
        model: footer.model.clone(),
        level_bits,
        tail: footer.tail.clone(),
        hint: hint.to_vec(),
        keep,
        width,
        kind,
        slam,
        palette,
    };
    CACHE.with(|cell| *cell.borrow_mut() = Some((key, out.clone())));
    out
}

pub fn input_frame(input: &Input, width: usize, footer: &Footer, now: Instant) -> Frame {
    let width = width.max(10);
    let shell_mode = input.text.starts_with('!') && input.find.is_none();
    let rule = cached_rule(shell_mode, width);
    let (hint, keep) = if let Some(find) = &input.find {
        (vec![piece("accent", find.count()), piece("2", " · enter/n older · N newer · esc close")], true)
    } else if let Some(flash) = input.flash_text(now) {
        (vec![piece("33", flash)], true)
    } else if input.card.is_some() {
        (vec![piece("2", format!("{} returns to your message", input.answer_shortcut.label()))], false)
    } else if input.vim.normal {
        (vec![piece("accent", "-- NORMAL --"), piece("2", " · i or a to type")], false)
    } else if shell_mode {
        (vec![piece("shell.bold", "! shell"), piece("2", " · the model sees the output · !! keeps it private")], false)
    } else {
        (vec![piece("2", if input.busy { BUSY_HINT } else { "? for shortcuts" })], false)
    };
    // the footer first: the stage's bar travels from where the footer's bar is
    let (footer, origin) = cached_footer_row(footer, &hint, keep, width, input.bar_kind, input.slam.is_some());
    // the lines above the input (Python's InputArea): while the model works, what it is doing and what waits for
    // it; while a context edit plays, the stage instead
    let mut rows = match &input.slam {
        Some(slam) => {
            let mut rows = vec![if input.busy { paint("rule", " ┆") } else { String::new() }];
            let stage =
                meter::stage(slam, width, crate::theme::current(), origin, Some(meter::mono_of(now)), input.bar_kind);
            rows.extend(stage.iter().map(|row| meter::paint(row)));
            rows
        }
        None if input.busy => busy_rows(&input.activity, &input.queued, width),
        None => vec![String::new()],
    };
    let start = rows.len();
    let card =
        input.card_rows(width, input.height.saturating_sub(rows.len() + if input.card.is_some() { 1 } else { 5 }));
    if input.card.is_some() {
        rows.extend(card);
        rows.push(footer);
        let cursor = input.position_card(start, rows.len());
        return Frame { rows, cursor };
    }
    if !card.is_empty() {
        rows.extend(card);
        rows.push(String::new());
    }
    rows.push(rule.clone());
    let top = rows.len();
    let cursor = if let Some(find) = &input.find {
        let (line, col) = find.row(width);
        rows.push(line);
        (top, col)
    } else {
        let shell = if input.text.starts_with("!!") { 2 } else { usize::from(input.text.starts_with('!')) };
        let prompt = if shell == 0 { paint("36;1", "› ") } else { paint("35;1", &format!("{} ", "!".repeat(shell))) };
        let placeholder = if input.busy { BUSY_PLACEHOLDER } else { PLACEHOLDER };
        let empty = input.text.is_empty();
        let text = if empty { placeholder } else { &input.text[shell..] };
        // Continuation lines always have a two-cell prefix. Only an initial `!! ` takes a third cell.
        let at_rel = input.at.saturating_sub(shell);
        let room = width - 2;
        let first_indent = shell.saturating_sub(1);
        let edge_hash = edge_fingerprint(text);
        let mut cache = input.wrap_cache.borrow_mut();
        let hit = cache.as_ref().is_some_and(|c| {
            c.text_rev == input.text_rev
                && c.empty == empty
                && c.busy == input.busy
                && c.text_len == text.len()
                && c.edge_hash == edge_hash
                && c.room == room
                && c.first_indent == first_indent
        });
        if !hit {
            let (lines, row_starts, last_col) = wrap_rows(text, room, first_indent);
            *cache = Some(WrapCache {
                text_rev: input.text_rev,
                empty,
                busy: input.busy,
                text_len: text.len(),
                edge_hash,
                room,
                first_indent,
                lines,
                row_starts,
                last_col,
            });
        }
        let cached = cache.as_ref().unwrap();
        let lines = &cached.lines;
        let (crow, ccol) = cursor_in_wrapped(text, &cached.row_starts, cached.last_col, at_rel, first_indent);
        let visible = input.height.saturating_sub(top + 2).clamp(1, 12);
        let start = input
            .input_scroll
            .get()
            .min(lines.len().saturating_sub(visible))
            .clamp((crow + 1).saturating_sub(visible), crow);
        input.input_scroll.set(start);
        for (i, line) in lines.iter().enumerate().skip(start).take(visible) {
            let prefix = if i == 0 { prompt.as_str() } else { "  " };
            let body = if empty { paint("2", line) } else { line.clone() };
            rows.push(format!("{prefix}{body}"));
        }
        (top + crow - start, if input.at < shell { input.at } else { 2 + ccol })
    };
    rows.push(rule);
    if input.menu_visible() {
        rows.extend(menu_rows(input, width));
    } else if input.help {
        let help = help_rows(width);
        let available = input.height.saturating_sub(if input.busy { 7 } else { 5 }).max(2);
        if help.len() > available {
            let count = available - 1;
            let pages = help.len().div_ceil(count);
            let page = input.help_page.min(pages - 1);
            rows.extend(help.into_iter().skip(page * count).take(count));
            rows.push(paint("2", &format!(" {}/{pages} · ↑↓ more · esc close", page + 1)));
        } else {
            rows.extend(help);
        }
    } else {
        if let Some(line) = &input.status_line {
            rows.push(clip(&line.replace('\t', "    "), width));
        }
        rows.push(footer);
    }
    input.position_card(start, rows.len());
    Frame { rows, cursor }
}

/// Above the input while the model works, as Python's `InputArea._layout` and `Session.activity` lay it out: the
/// thread going on from the log (┆); the activity line and what is under it; each queued message with when the
/// model gets it (the last one with the key that takes it back, where that fits); then a blank line.
fn busy_rows(activity: &[String], queued: &[String], width: usize) -> Vec<String> {
    let mut rows = vec![paint("rule", " ┆")];
    if activity.is_empty() {
        rows.push(String::new());
    }
    rows.extend(activity.iter().cloned());
    for (n, text) in queued.iter().enumerate() {
        let first = crate::util::splitlines(text).next().unwrap_or("");
        let mut note = " · at the next step".to_string();
        if n + 1 == queued.len() && width_of(first) + note.chars().count() + 26 <= width {
            note += " · ↑ takes it back";
        }
        let room = width.saturating_sub(8 + note.chars().count()).max(12);
        rows.push(paint("rule", " │  ") + &paint("36", "↳ ") + &paint("2", &(fit(first, room) + &note)));
    }
    rows.push(String::new());
    rows
}

/// What the activity line says, read off the renderer and the session as Python's `Session.activity` reads them.
#[derive(Debug, Clone, Default)]
pub struct Doing {
    /// What the model is doing: the reasoning step's title, writing, running a command, a retry ("Stopping" once
    /// the person stopped the turn).
    pub doing: String,
    /// Seconds since the turn started.
    pub elapsed: f64,
    /// Characters streamed this turn; a token is about four.
    pub chars: usize,
    /// The turn is being stopped: its key is not offered again.
    pub stopping: bool,
    /// The command running now, for how many seconds, and the last lines it has written.
    pub command: Option<(String, f64, Vec<String>)>,
}

/// A line of a command's output as text to show in a cell grid: tabs set out, colours and other escapes left out
/// (Python's `ui.plain_line`).
fn plain_line(line: &str) -> String {
    let mut out = String::new();
    let mut col = 0;
    for c in line.chars() {
        match c {
            '\t' => {
                let n = 4 - col % 4;
                out.extend(std::iter::repeat_n(' ', n));
                col += n;
            }
            '\n' | '\r' => {
                out.push(c);
                col = 0;
            }
            _ => {
                out.push(c);
                col += 1;
            }
        }
    }
    crate::render::clean(&out)
}

/// The activity line while the model works, as Python's `Session.activity` draws it: a dot that breathes in the
/// accent; what the model is doing with a band of light running along it; how long the turn has taken, how much
/// has streamed and the key that stops it (a narrow screen gives up the key, then the count). Under it a running
/// command with its own clock and the last lines it has written. *now* (seconds on any clock) moves the light.
pub fn activity_rows(d: &Doing, now: f64, width: usize) -> Vec<String> {
    let p = crate::theme::current();
    let pulse = 0.5 + 0.5 * (now * 2.0 * std::f64::consts::PI / meter::BREATH).sin();
    let mut line = String::with_capacity(width.saturating_mul(3).max(96));
    meter::paint_rgb_into(" ● ", meter::tint_rgb(p.dim, p.accent, 0.35 + 0.65 * pulse, 0.0), &mut line);
    let mut parts = vec![crate::render::duration(d.elapsed)];
    let tokens = (d.chars as f64 / 4.0).round_ties_even();
    if tokens != 0.0 {
        parts.push(format!("↓ {} tokens", crate::render::kfmt(tokens).to_lowercase()));
    }
    if !d.stopping {
        parts.push("esc to interrupt".into());
    }
    let joined = |parts: &[String]| format!("  {}", parts.join(" · "));
    // what is being done comes before the key and the count
    while parts.len() > 1 && width_of(&d.doing) + joined(&parts).chars().count() + 5 > width {
        parts.pop();
    }
    let tail = joined(&parts);
    let mut doing = fit(&d.doing, width.saturating_sub(tail.chars().count() + 6).max(12));
    if !doing.ends_with('…') {
        doing.push('…');
    }
    meter::paint_shimmer_into(&doing, now, p, meter::is_dark(p), &mut line);
    line += &paint("2", &tail);
    let mut rows = vec![line];
    if let Some((command, secs, lines)) = &d.command {
        let clock = format!(" · {}", crate::render::duration(*secs));
        let first = crate::util::splitlines(command.trim()).next().unwrap_or("");
        let room = width.saturating_sub(8 + clock.chars().count()).max(12);
        let mut cmd_row = paint("rule", " │  ");
        meter::paint_hex_into("$ ", p.shell, &mut cmd_row);
        cmd_row.push_str(&fit(first, room));
        cmd_row.push_str(&paint("2", &clock));
        rows.push(cmd_row);
        // the tail of what it has written so far
        for l in lines {
            rows.push(paint("rule", " │    ") + &paint("2", &fit(&plain_line(l), width.saturating_sub(8).max(12))));
        }
    }
    rows
}

#[derive(Debug, PartialEq)]
pub enum Pick {
    Edit,
    Chosen(String),
    Cancel,
}

/// A list to choose one from with the arrow keys. Typing filters it; Enter on a filter that matches nothing takes
/// the typed text, so a model the list does not know can still be named.
pub struct Picker {
    pub title: String,
    /// (value, description)
    pub items: Vec<(String, String)>,
    lower: Vec<(String, String)>,
    pub current: String,
    pub filter: String,
    /// The marked row, as an index into `visible()`.
    pub at: usize,
}

impl Picker {
    pub fn new(title: &str, items: Vec<(String, String)>, current: &str) -> Picker {
        let at = items.iter().position(|(v, _)| v == current).unwrap_or(0);
        let lower = items.iter().map(|(v, d)| (v.to_lowercase(), d.to_lowercase())).collect();
        Picker { title: title.into(), items, lower, current: current.into(), filter: String::new(), at }
    }

    pub fn visible(&self) -> Vec<usize> {
        if self.filter.is_empty() {
            return (0..self.items.len()).collect();
        }
        let f = self.filter.to_lowercase();
        (0..self.items.len())
            .filter(|&i| {
                if let Some((v, d)) = self.lower.get(i) {
                    v.contains(&f) || d.contains(&f)
                } else {
                    let (v, d) = &self.items[i];
                    v.to_lowercase().contains(&f) || d.to_lowercase().contains(&f)
                }
            })
            .collect()
    }

    pub fn handle(&mut self, key: Key) -> Pick {
        let shown = self.visible();
        match key {
            Key::Esc | Key::CtrlC | Key::CtrlD | Key::Model => return Pick::Cancel,
            Key::Enter => {
                return match shown.get(self.at) {
                    Some(&i) => Pick::Chosen(self.items[i].0.clone()),
                    None if !self.filter.trim().is_empty() => Pick::Chosen(self.filter.trim().to_string()),
                    None => Pick::Edit,
                };
            }
            Key::Up => self.at = self.at.saturating_sub(1),
            Key::Down => self.at = (self.at + 1).min(shown.len().saturating_sub(1)),
            Key::Char(c) => {
                self.filter.push(c);
                self.at = 0;
            }
            Key::Paste(s) => {
                self.filter.push_str(s.trim());
                self.at = 0;
            }
            Key::Backspace => {
                self.filter.pop();
                self.at = 0;
            }
            Key::ToStart | Key::WordBack => {
                self.filter.clear();
                self.at = 0;
            }
            _ => {}
        }
        Pick::Edit
    }
}

pub fn picker_frame(p: &Picker, width: usize) -> Frame {
    let width = width.max(10);
    let mut rows = vec![paint("2", &"─".repeat(width))];
    let head = format!("  {}", p.title);
    let typed = if p.filter.is_empty() { String::new() } else { format!("  {}", p.filter) };
    let hint = if p.filter.is_empty() { "  type to filter" } else { "" };
    let title_row = paint("1", &head) + &typed + &paint("2", hint);
    let cursor = (1, (width_of(&head) + width_of(&typed)).min(width - 1));
    rows.push(title_row);
    let shown = p.visible();
    let start = p.at.saturating_sub(PICKER_ROWS / 2).min(shown.len().saturating_sub(PICKER_ROWS));
    let label_w = shown.iter().map(|&i| width_of(&p.items[i].0)).max().unwrap_or(0).min(40) + 3;
    for (row, &i) in shown.iter().enumerate().skip(start).take(PICKER_ROWS) {
        let (value, about) = &p.items[i];
        let marked = row == p.at;
        let now = if *value == p.current { "✓ " } else { "  " };
        let label = format!("{now}{:<label_w$}", fit(value, label_w - 1), label_w = label_w);
        let room = width.saturating_sub(label_w + 6);
        let about = if about != value && room >= 12 { fit(about, room) } else { String::new() };
        rows.push(if marked {
            paint("36;1", " ❯ ") + &paint("36", &label) + &paint("2", &about)
        } else {
            "   ".to_string() + &label + &paint("2", &about)
        });
    }
    if shown.is_empty() {
        let none = if p.filter.trim().is_empty() {
            "  nothing to choose".to_string()
        } else {
            format!("  no match · enter uses \"{}\"", p.filter.trim())
        };
        rows.push(paint("2", &fit(&none, width - 1)));
    } else if shown.len() > PICKER_ROWS {
        rows.push(paint("2", &format!("   {} of {} · ↑↓ for more", p.at + 1, shown.len())));
    }
    rows.push(paint("2", "  enter choose · esc cancel"));
    Frame { rows, cursor }
}

/// The input history in the file rustyline wrote before: "#V2", then one entry a line with "\" and line breaks
/// escaped. A file without the header has one entry a line.
pub fn load_history(text: &str) -> Vec<String> {
    let mut lines = text.lines();
    let escaped = text.starts_with("#V2");
    if escaped {
        lines.next();
    }
    lines
        .filter(|l| !l.is_empty())
        .map(|l| {
            if !escaped {
                return l.to_string();
            }
            let mut out = String::new();
            let mut chars = l.chars();
            while let Some(c) = chars.next() {
                match (c, chars.clone().next()) {
                    ('\\', Some('n')) => {
                        out.push('\n');
                        chars.next();
                    }
                    ('\\', Some('\\')) => {
                        out.push('\\');
                        chars.next();
                    }
                    _ => out.push(c),
                }
            }
            out
        })
        .collect()
}

/// The last *keep* entries in the format `load_history` reads (and rustyline too).
pub fn save_history(entries: &[String], keep: usize) -> String {
    let mut out = String::from("#V2\n");
    for e in &entries[entries.len().saturating_sub(keep)..] {
        out += &e.replace('\\', "\\\\").replace('\n', "\\n");
        out.push('\n');
    }
    out
}

// ---- the welcome (brand.py) ---------------------------------------------------------------------------------- //
// The logo's script f drawn as one thin stroke in braille cells, with the name and the slogan beside it. The
// spectrum runs along the stroke as in the logo: from the left tip up over the loop, down the stem, round the lower
// loop and out to the right tip.

const MARK: [&str; 6] = ["   ⢰⠋⢳", "   ⢸ ⡼", "   ⣼⠞⠁", "⣠⠴⠚⣇⣠⠤⠖⠒⠂", " ⡴⢋⡇", " ⢧⡼"];
/// How far along the stroke each cell is: 0 the left tip, z the right one.
const ALONG: [&str; 6] = ["   eca", "   g 7", "   i55", "123wwxyzz", " tvv", " ro"];
pub const MARK_WIDTH: usize = 9;
const SCALE: &str = "0123456789abcdefghijklmnopqrstuvwxyz";
pub const SLOGAN: &str = "Give the model a freehand!";

/// The colour at *t* (0..1) along the spectrum, its stops spread evenly (meter.ramp).
fn ramp(t: f64) -> (u8, u8, u8) {
    let colors = &crate::theme::current().spectrum;
    let t = t.clamp(0.0, 1.0) * (colors.len() - 1) as f64;
    let i = (t as usize).min(colors.len() - 2);
    let f = t - i as f64;
    let part = |c: &str, j| u8::from_str_radix(&c[j..j + 2], 16).unwrap() as f64;
    let mix = |j| {
        let a = part(colors[i], j);
        (a + (part(colors[i + 1], j) - a) * f).round() as u8
    };
    (mix(1), mix(3), mix(5))
}

fn rgb(code: &str, (r, g, b): (u8, u8, u8), text: &str) -> String {
    format!("\x1b[{code}38;2;{r};{g};{b}m{text}\x1b[0m")
}

fn mark_row(i: usize) -> String {
    let mut out = String::new();
    for (ch, at) in MARK[i].chars().zip(ALONG[i].chars()) {
        if ch == ' ' {
            out.push(' ');
        } else {
            let t = SCALE.find(at).unwrap_or(0) as f64 / (SCALE.len() - 1) as f64;
            out += &rgb("", ramp(t), &ch.to_string());
        }
    }
    out + &" ".repeat(MARK_WIDTH - MARK[i].chars().count())
}

/// The welcome, a string per row: the f with the name, the version, the slogan and *lines* (what this session is)
/// beside it. A terminal too narrow for the drawing gets the same text alone.
pub fn banner_rows(version: &str, lines: &[String], width: usize) -> Vec<String> {
    banner_at(version, lines, width, width >= MARK_WIDTH + 24)
}

pub(crate) fn banner_at(version: &str, lines: &[String], width: usize, drawn: bool) -> Vec<String> {
    let room = width.saturating_sub(if drawn { MARK_WIDTH + 5 } else { 2 });
    let name = "FreehandR";
    let left = room.saturating_sub(width_of(name));
    let version = if width_of(version) + 3 > left { version.trim_end_matches(" (Rust)") } else { version };
    let mut head = paint("1", &fit(name, room));
    head += &paint("2", &fit(&format!("  v{version}"), left));
    let mut beside = vec![String::new(), head, paint("3;2", &fit(SLOGAN, room)), String::new()];
    beside.extend(lines.iter().map(|l| paint("2", &fit(l, room))));
    if !drawn {
        return beside[1..].iter().map(|row| format!("  {row}")).collect();
    }
    (0..MARK.len().max(beside.len()))
        .map(|i| {
            let drawing = if i < MARK.len() { mark_row(i) } else { " ".repeat(MARK_WIDTH) };
            match beside.get(i).filter(|t| !t.is_empty()) {
                Some(text) => format!("  {drawing}   {text}"),
                None if width < MARK_WIDTH + 2 => clip(&format!("  {drawing}"), width),
                None => format!("  {drawing}").trim_end().to_string(),
            }
        })
        .collect()
}

/// The room beside the drawing for a line of the welcome.
pub fn banner_room(width: usize) -> usize {
    width.saturating_sub(if width < MARK_WIDTH + 24 { 2 } else { MARK_WIDTH + 5 }).saturating_sub(1)
}

/// "model · effort", and the extras after it while they fit in *room* (the first one is given up last).
pub fn about_line(parts: &[String], extra: &[String], room: usize) -> String {
    let mut extra = extra.to_vec();
    loop {
        let all: Vec<&String> = parts.iter().chain(extra.iter()).collect();
        let line = all.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" · ");
        if extra.is_empty() || width_of(&line) <= room {
            return line;
        }
        extra.pop();
    }
}

/// A folder that is too long keeps its end, which is what tells it apart.
pub fn short_place(path: &str, home: Option<&str>, room: usize) -> String {
    let p = match home {
        Some(h) if !h.is_empty() && (path == h || path.starts_with(&format!("{h}/"))) => {
            format!("~{}", &path[h.len()..])
        }
        _ => path.to_string(),
    };
    if width_of(&p) <= room || room == 0 {
        return p;
    }
    let mut used = 1;
    let mut start = p.len();
    for (idx, c) in p.char_indices().rev() {
        let w = cell(c).1;
        if used + w > room {
            break;
        }
        start = idx;
        used += w;
    }
    format!("…{}", &p[start..])
}

/// Save the input history, the last *keep* entries. What was typed can hold a secret, so the file is the owner's
/// alone (rustyline made it so too), and an older file that others could read is made private.
pub fn write_history(path: &std::path::Path, entries: &[String], keep: usize) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    f.write_all(save_history(entries, keep).as_bytes())
}

/// Where a frame of *need* rows goes when the text above it ends at row *floor* of a terminal *height* rows high: at
/// the bottom, as in a full-screen program. Returns how many rows the text must scroll up first (the frame does not
/// fit below it), the row where the text then ends, and the frame's first row.
pub fn pinned(floor: u16, height: u16, need: u16) -> (u16, u16, u16) {
    let height = height.max(1);
    let floor = floor.min(height - 1);
    let need = need.min(height);
    let scroll = (floor + need).saturating_sub(height);
    (scroll, floor - scroll, height - need)
}

/// The terminal in raw mode while a frame is shown. Dropping it gives the terminal back as it was.
pub struct Screen {
    out: io::Stdout,
    buf: Vec<u8>,
    /// The row of the frame the cursor is on: drawing again starts that many rows up (when not pinned).
    row: usize,
    /// The terminal row where the text above ends; the frame is pinned to the bottom below it. None when the
    /// terminal did not say where its cursor is: the frame is then drawn right under the text.
    floor: Option<u16>,
}

impl Screen {
    pub fn open() -> io::Result<Screen> {
        terminal::enable_raw_mode()?;
        let mut out = io::stdout();
        queue!(out, event::EnableBracketedPaste)?;
        out.flush()?;
        let floor = cursor::position().ok().map(|(col, row)| if col > 0 { row + 1 } else { row });
        Ok(Screen { out, buf: Vec::with_capacity(2048), row: 0, floor })
    }

    pub fn width(&self) -> usize {
        terminal::size().map(|(w, _)| w as usize).unwrap_or(80)
    }

    fn write_top(&mut self) -> io::Result<()> {
        if let Some(floor) = self.floor {
            let height = terminal::size().map(|(_, h)| h).unwrap_or(24);
            queue!(self.buf, cursor::MoveTo(0, floor.min(height.saturating_sub(1))))?;
            return Ok(());
        }
        queue!(self.buf, cursor::MoveToColumn(0))?;
        if self.row > 0 {
            queue!(self.buf, cursor::MoveUp(self.row as u16))?;
        }
        self.row = 0;
        Ok(())
    }

    pub fn draw(&mut self, f: &Frame) -> io::Result<()> {
        self.buf.clear();
        let Some(floor) = self.floor else {
            self.write_top()?;
            queue!(self.buf, terminal::Clear(terminal::ClearType::FromCursorDown))?;
            for (i, row) in f.rows.iter().enumerate() {
                if i > 0 {
                    self.buf.extend_from_slice(b"\r\n");
                }
                self.buf.extend_from_slice(row.as_bytes());
            }
            let up = f.rows.len().saturating_sub(1).saturating_sub(f.cursor.0);
            if up > 0 {
                queue!(self.buf, cursor::MoveUp(up as u16))?;
            }
            queue!(self.buf, cursor::MoveToColumn(f.cursor.1 as u16))?;
            self.row = f.cursor.0;
            self.out.write_all(&self.buf)?;
            return self.out.flush();
        };
        let height = terminal::size().map(|(_, h)| h).unwrap_or(24).max(1);
        let need = f.rows.len().min(height as usize) as u16;
        let (scroll, floor, first) = pinned(floor, height, need);
        if scroll > 0 {
            // line feeds on the last row push the text above up, into the scrollback
            queue!(self.buf, cursor::MoveTo(0, height - 1))?;
            self.buf.resize(self.buf.len() + scroll as usize, b'\n');
        }
        self.floor = Some(floor);
        queue!(self.buf, cursor::MoveTo(0, floor), terminal::Clear(terminal::ClearType::FromCursorDown))?;
        queue!(self.buf, cursor::MoveTo(0, first))?;
        let shown = &f.rows[f.rows.len() - need as usize..];
        for (i, row) in shown.iter().enumerate() {
            if i > 0 {
                self.buf.extend_from_slice(b"\r\n");
            }
            self.buf.extend_from_slice(row.as_bytes());
        }
        let row = (f.cursor.0 + need as usize).saturating_sub(f.rows.len());
        queue!(self.buf, cursor::MoveTo(f.cursor.1 as u16, first + row as u16))?;
        self.out.write_all(&self.buf)?;
        self.out.flush()
    }

    pub fn clear(&mut self) -> io::Result<()> {
        self.buf.clear();
        self.write_top()?;
        queue!(self.buf, terminal::Clear(terminal::ClearType::FromCursorDown))?;
        self.out.write_all(&self.buf)?;
        self.out.flush()
    }

    /// The next key, or None when *wait* passed first.
    pub fn key(&self, wait: Option<Duration>) -> io::Result<Option<Key>> {
        if let Some(t) = wait {
            if !event::poll(t)? {
                return Ok(None);
            }
        }
        event::read().map(|event| key_of(&event))
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = queue!(self.out, event::DisableBracketedPaste);
        let _ = self.out.flush();
        let _ = terminal::disable_raw_mode();
    }
}

pub enum Read {
    Line(String),
    Quit,
    Model,
}

/// Show the input until the person sends a message, quits or asks for the model picker. A sent message stays on
/// the screen above, as the conversation's record of it.
pub fn read_line(input: &mut Input, footer: &Footer) -> io::Result<Read> {
    let mut screen = Screen::open()?;
    loop {
        let now = Instant::now();
        screen.draw(&input_frame(input, screen.width(), footer, now))?;
        let Some(key) = screen.key(input.next_wake(now))? else { continue };
        if key == Key::Redraw && !input.help {
            screen.clear()?;
        }
        let outcome = input.handle(key, Instant::now());
        let done = match outcome {
            Outcome::Edit | Outcome::Stop | Outcome::TakeBack | Outcome::Answer(..) => continue,
            Outcome::Submit(text) => Read::Line(text),
            Outcome::Quit => Read::Quit,
            Outcome::Model => Read::Model,
        };
        screen.clear()?;
        drop(screen);
        return Ok(done);
    }
}

/// Show the picker until the person chooses or backs out.
pub fn pick(p: &mut Picker) -> io::Result<Option<String>> {
    let mut screen = Screen::open()?;
    loop {
        screen.draw(&picker_frame(p, screen.width()))?;
        let Some(key) = screen.key(None)? else { continue };
        let result = match p.handle(key) {
            Pick::Edit => continue,
            Pick::Chosen(v) => Some(v),
            Pick::Cancel => None,
        };
        screen.clear()?;
        return Ok(result);
    }
}

// ---- the full screen ------------------------------------------------------------------------------------------- //

/// How many lines of the log the terminal keeps when the session ends (Python's `ui.SCROLLBACK_LINES`).
pub const SCROLLBACK_LINES: usize = 5000;
/// Into the alternate screen, with line wrap off and bracketed paste on; out of it with wrap on and the cursor shown
/// (Python's `Session.run`: prompt_toolkit turns wrap off while it draws, and left off every long line in the shell
/// afterwards would be cut at the edge).
const ENTER: &str = "\x1b[?1049h\x1b[?7l\x1b[?2004h";
const LEAVE: &str = "\x1b[?2004l\x1b[?1049l\x1b[?7h\x1b[?25h";

const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1015h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1000l\x1b[?1015l\x1b[?1006l\x1b[?1002l\x1b[?1003l";
static MOUSE: AtomicBool = AtomicBool::new(false);

pub fn mouse_enabled() -> bool {
    MOUSE.load(Ordering::SeqCst)
}

pub fn mouse(enabled: bool) {
    MOUSE.store(enabled, Ordering::SeqCst);
    let mut out = io::stdout().lock();
    let _ = out.write_all(if enabled { MOUSE_ON } else { MOUSE_OFF }.as_bytes());
    let _ = out.flush();
}

/// Something was drawn on the full screen past its painter (a picker, an editor, a command's echo): the next draw
/// starts over.
static DRAWN_OVER: AtomicBool = AtomicBool::new(false);

pub fn drawn_over() {
    DRAWN_OVER.store(true, Ordering::SeqCst);
}

mod log;
mod navigation;
pub use log::ScreenLog;
pub use navigation::copy;

/// The renderer's output on the full screen: what it writes goes into the log. A character split between two
/// writes waits for its end.
pub struct LogWriter {
    log: Arc<ScreenLog>,
    carry: Vec<u8>,
}

impl LogWriter {
    pub fn new(log: Arc<ScreenLog>) -> LogWriter {
        LogWriter { log, carry: vec![] }
    }
}

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.carry.extend_from_slice(buf);
        let used = match std::str::from_utf8(&self.carry) {
            Ok(text) => {
                self.log.write(text);
                self.carry.len()
            }
            Err(e) if e.error_len().is_none() => {
                let n = e.valid_up_to();
                self.log.write(std::str::from_utf8(&self.carry[..n]).unwrap_or_default());
                n
            }
            Err(_) => {
                self.log.write(&String::from_utf8_lossy(&self.carry));
                self.carry.len()
            }
        };
        self.carry.drain(..used);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The marks Python's log keeps for a copy (where the text starts beside the thread, where a line was wrapped);
/// never shown.
pub(crate) fn strip_marks_cow(line: &str) -> std::borrow::Cow<'_, str> {
    // U+2062..=U+2064 all start with UTF-8 lead byte 0xE2 0x81.
    if !line.as_bytes().windows(2).any(|w| w == [0xe2, 0x81]) {
        return std::borrow::Cow::Borrowed(line);
    }
    std::borrow::Cow::Owned(line.chars().filter(|c| !('\u{2062}'..='\u{2064}').contains(c)).collect())
}

pub(crate) fn strip_marks(line: &str) -> String {
    strip_marks_cow(line).into_owned()
}

fn strip_osc_cow(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.as_bytes().windows(2).any(|w| w == b"\x1b]") {
        return std::borrow::Cow::Borrowed(text);
    }
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut i = 0;
    while i + 1 < b.len() {
        if b[i] == 0x1b && b[i + 1] == b']' {
            let mut j = i + 2;
            while j < b.len() && b[j] != 0x07 && b[j] != 0x1b {
                j += 1;
            }
            let end = if j < b.len() && b[j] == 0x07 {
                Some(j + 1)
            } else if j + 1 < b.len() && b[j] == 0x1b && b[j + 1] == b'\\' {
                Some(j + 2)
            } else {
                None
            };
            if let Some(end) = end {
                out.push_str(&text[last..i]);
                i = end;
                last = end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    std::borrow::Cow::Owned(out)
}

/// A log line as the screen shows it (Python's `ScreenLog._read`): what follows its last carriage return, without
/// OSC sequences (prompt_toolkit reads none: their words would stay) or marks.
fn shown_cow(line: &str) -> std::borrow::Cow<'_, str> {
    let tail = line.rsplit('\r').next().unwrap_or(line);
    match strip_osc_cow(tail) {
        std::borrow::Cow::Borrowed(s) => strip_marks_cow(s),
        std::borrow::Cow::Owned(s) => match strip_marks_cow(&s) {
            std::borrow::Cow::Borrowed(_) => std::borrow::Cow::Owned(s),
            std::borrow::Cow::Owned(t) => std::borrow::Cow::Owned(t),
        },
    }
}

/// What the terminal keeps once the full screen is left (Python's `Session.run`): the newest *keep* log lines, each
/// closing its colours, the last one (where the next print would go) too, so a blank line comes before what follows.
pub fn scrollback(lines: &[String], keep: usize) -> String {
    let slice = &lines[lines.len().saturating_sub(keep)..];
    let cap: usize = slice.iter().map(|l| l.len() + 6).sum();
    let mut out = String::with_capacity(cap);
    for l in slice {
        let tail = l.rsplit('\r').next().unwrap_or(l);
        out.push_str(&strip_marks_cow(tail));
        out.push_str("\x1b[0m\n");
    }
    out
}

/// The whole screen, *height* rows: the log in the pane above *f*, from the pane's top while it is short and with
/// its newest line at the pane's foot once it is full (Python's log window over the input area), then *f*. A frame
/// taller than the screen keeps its end.
pub fn compose(log: &ScreenLog, f: &Frame, height: usize) -> Frame {
    let need = f.rows.len().min(height);
    let pane = height - need;
    let skip = f.rows.len() - need;
    let mut rows = log.view(pane);
    rows.resize(pane, String::new());
    rows.extend(f.rows[skip..].iter().cloned());
    Frame { rows, cursor: (pane + f.cursor.0.saturating_sub(skip), f.cursor.1) }
}

/// *row* cut to *width* cells, for a screen that does not wrap (there a longer row would pile its tail into the last
/// cell): colour codes kept, other terminal sequences and control characters left out, tabs as spaces.
fn clip_into(row: &str, width: usize, out: &mut String) {
    const TAB_SPACES: &str = "        ";
    let bytes = row.as_bytes();
    let mut i = 0;
    let mut used = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    let start = i - 1;
                    i += 1;
                    while i < bytes.len() {
                        let d = bytes[i];
                        i += 1;
                        if (b'@'..=b'~').contains(&d) {
                            if d == b'm' {
                                out.push_str(&row[start..i]);
                            }
                            break;
                        }
                    }
                }
                b']' => {
                    i += 1;
                    while i < bytes.len() {
                        let d = bytes[i];
                        i += 1;
                        if d == 0x07 {
                            break;
                        }
                        if d == 0x1b && i < bytes.len() && bytes[i] == b'\\' {
                            i += 1;
                            break;
                        }
                    }
                }
                _ => {
                    // Consume one full UTF-8 scalar after ESC just like chars().next().
                    let c = row[i..].chars().next().unwrap();
                    i += c.len_utf8();
                }
            }
            continue;
        }
        if (0x20..0x7f).contains(&b) {
            let run_start = i;
            let room = width.saturating_sub(used);
            let limit = (i + room).min(bytes.len());
            while i < limit && (0x20..0x7f).contains(&bytes[i]) {
                i += 1;
            }
            let took = i - run_start;
            if took > 0 {
                out.push_str(&row[run_start..i]);
                used += took;
            }
            if i < bytes.len() && (0x20..0x7f).contains(&bytes[i]) {
                break;
            }
            continue;
        }
        if b == b'\t' {
            let w = 8 - used % 8;
            if used + w > width {
                break;
            }
            out.push_str(&TAB_SPACES[..w]);
            used += w;
            i += 1;
            continue;
        }
        let c = row[i..].chars().next().unwrap();
        i += c.len_utf8();
        if c.is_control() {
            continue;
        }
        let w = c.width().unwrap_or(0);
        if used + w > width {
            break;
        }
        out.push(c);
        used += w;
    }
}

fn clip(row: &str, width: usize) -> String {
    let mut out = String::with_capacity(row.len());
    clip_into(row, width, &mut out);
    out
}

/// The terminal on one fixed full screen for the whole session, as the Python Freehand runs it: the alternate screen
/// (entered once and left once, at the end), raw mode, no line wrap, bracketed paste and optional mouse capture.
/// Each draw writes only the rows that changed. Dropping it gives the terminal back as it was.
pub struct FullScreen {
    out: io::Stdout,
    /// The rows as last drawn, at `size`; a new size draws them all again.
    shown: Vec<String>,
    buf: String,
    row_buf: String,
    size: (u16, u16),
    cursor: (usize, usize),
    last_log: Option<(u64, usize, usize, usize)>,
    /// Entered here: dropping it leaves the screen (a picker drawn over the session's screen leaves it as is).
    own: bool,
}

impl FullScreen {
    pub fn enter() -> io::Result<FullScreen> {
        terminal::enable_raw_mode()?;
        let mut screen = FullScreen::over();
        screen.own = true;
        keep_panics();
        ON_SCREEN.store(true, Ordering::SeqCst);
        write!(screen.out, "{ENTER}\x1b[H\x1b[2J")?;
        screen.out.flush()?;
        Ok(screen)
    }

    fn over() -> FullScreen {
        FullScreen {
            out: io::stdout(),
            shown: vec![],
            buf: String::with_capacity(4096),
            row_buf: String::with_capacity(256),
            size: (0, 0),
            cursor: (0, 0),
            last_log: None,
            own: false,
        }
    }

    /// (columns, rows)
    pub fn size(&self) -> (usize, usize) {
        let (w, h) = terminal::size().unwrap_or((80, 24));
        (w.max(1) as usize, h.max(1) as usize)
    }

    /// Draw *f*, one row per terminal row as `compose` makes it, and put the cursor where it says.
    pub fn draw(&mut self, f: &Frame) -> io::Result<()> {
        let size = self.size();
        self.last_log = None;
        self.draw_slice(&f.rows, f.cursor, size, 0)
    }

    /// Draw *log* above *f* directly without cloning the log pane or comparing unchanged log rows.
    pub fn draw_composed(&mut self, log: &ScreenLog, f: &Frame, size: (usize, usize)) -> io::Result<()> {
        use std::fmt::Write as _;
        let (width, height) = size;
        let size_u16 = (width as u16, height as u16);
        let need = f.rows.len().min(height);
        let pane = height - need;
        let skip = f.rows.len() - need;
        let cursor = (pane + f.cursor.0.saturating_sub(skip), f.cursor.1);
        let (ver, off, log_rows) = log.view_shared(pane);
        self.buf.clear();
        let full = DRAWN_OVER.swap(false, Ordering::SeqCst) || size_u16 != self.size;
        if full {
            self.size = size_u16;
            self.shown.clear();
            self.last_log = None;
            self.buf.push_str("\x1b[0m\x1b[2J");
        }
        let log_key = (ver, off, pane, width);
        let skip_log = !full && self.last_log == Some(log_key) && self.shown.len() >= pane;
        let mut hidden = !self.buf.is_empty();
        if hidden {
            self.buf.push_str("\x1b[?25l");
        }
        let mut emit = |i: usize, row_text: &str, shown: &mut Vec<String>, buf: &mut String, row_buf: &mut String| {
            let changed = shown.get(i).map(String::as_str) != Some(row_text);
            if changed {
                if !hidden {
                    buf.push_str("\x1b[?25l");
                    hidden = true;
                }
                row_buf.clear();
                clip_into(row_text, width, row_buf);
                let _ = write!(buf, "\x1b[{};1H\x1b[0m\x1b[2K", i + 1);
                color::screen_into(row_buf, buf);
                buf.push_str("\x1b[0m");
                if let Some(slot) = shown.get_mut(i) {
                    slot.clear();
                    slot.push_str(row_text);
                } else {
                    if shown.len() < i {
                        shown.resize(i, String::new());
                    }
                    shown.push(row_text.to_owned());
                }
            }
        };
        if !skip_log {
            for i in 0..pane {
                let row_text = log_rows.get(i).map(String::as_str).unwrap_or("");
                emit(i, row_text, &mut self.shown, &mut self.buf, &mut self.row_buf);
            }
        }
        for (j, row_text) in f.rows[skip..].iter().enumerate() {
            emit(pane + j, row_text, &mut self.shown, &mut self.buf, &mut self.row_buf);
        }
        self.shown.truncate(height);
        self.last_log = Some(log_key);
        if !hidden && self.cursor == cursor {
            return Ok(());
        }
        if !hidden {
            self.buf.push_str("\x1b[?25l");
        }
        let (row, col) = (cursor.0.min(height - 1), cursor.1.min(width - 1));
        let _ = write!(self.buf, "\x1b[{};{}H\x1b[?25h", row + 1, col + 1);
        self.out.write_all(self.buf.as_bytes())?;
        self.out.flush()?;
        self.cursor = cursor;
        Ok(())
    }

    fn draw_slice(
        &mut self,
        rows_slice: &[String],
        cursor: (usize, usize),
        (width, height): (usize, usize),
        start_row: usize,
    ) -> io::Result<()> {
        use std::fmt::Write as _;
        let size = (width as u16, height as u16);
        self.buf.clear();
        if DRAWN_OVER.swap(false, Ordering::SeqCst) || size != self.size {
            // a new size, or drawn over: everything again on a clean screen
            self.size = size;
            self.shown.clear();
            self.buf.push_str("\x1b[0m\x1b[2J");
        }
        let rows = rows_slice.len().min(height);
        let mut hidden = !self.buf.is_empty();
        if hidden {
            self.buf.push_str("\x1b[?25l");
        }
        for (i, row_text) in rows_slice.iter().take(rows).enumerate().skip(start_row) {
            if self.shown.get(i) != Some(row_text) {
                if !hidden {
                    self.buf.push_str("\x1b[?25l");
                    hidden = true;
                }
                self.row_buf.clear();
                clip_into(row_text, width, &mut self.row_buf);
                let _ = write!(self.buf, "\x1b[{};1H\x1b[0m\x1b[2K", i + 1);
                color::screen_into(&self.row_buf, &mut self.buf);
                self.buf.push_str("\x1b[0m");
                if let Some(slot) = self.shown.get_mut(i) {
                    slot.clone_from(row_text);
                } else {
                    if self.shown.len() < i {
                        self.shown.resize(i, String::new());
                    }
                    self.shown.push(row_text.clone());
                }
            }
        }
        self.shown.truncate(rows);
        if !hidden && self.cursor == cursor {
            return Ok(());
        }
        if !hidden {
            self.buf.push_str("\x1b[?25l");
        }
        let (row, col) = (cursor.0.min(height - 1), cursor.1.min(width - 1));
        let _ = write!(self.buf, "\x1b[{};{}H\x1b[?25h", row + 1, col + 1);
        self.out.write_all(self.buf.as_bytes())?;
        self.out.flush()?;
        self.cursor = cursor;
        Ok(())
    }

    /// Something else drew on the screen (a picker, an editor, Ctrl-L): the next draw starts over.
    pub fn invalidate(&mut self) {
        self.size = (0, 0);
        self.last_log = None;
    }

    /// The next key, or None when *wait* passed first.
    pub fn key(&self, wait: Option<Duration>) -> io::Result<Option<Key>> {
        appearance::key(wait)
    }

    /// Drain an already-buffered key without blocking.
    pub fn try_key(&self) -> Option<Key> {
        appearance::try_key()
    }
}

impl Drop for FullScreen {
    fn drop(&mut self) {
        if self.own {
            appearance::close();
            let _ = write!(self.out, "\x1b[0m{MOUSE_OFF}{LEAVE}");
            let _ = self.out.flush();
            let _ = terminal::disable_raw_mode();
            ON_SCREEN.store(false, Ordering::SeqCst);
            for message in take_panics() {
                eprintln!("{message}");
            }
        }
    }
}

/// Whether the full screen is up. A panic's message written to it would be drawn over, and go with the alternate
/// screen when that is left; meanwhile they are kept: a turn's goes in the log, and leaving the screen prints the rest.
static ON_SCREEN: AtomicBool = AtomicBool::new(false);
static PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn keep_panics() {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if ON_SCREEN.load(Ordering::SeqCst) {
                let thread = std::thread::current();
                let message = format!("thread '{}' {info}", thread.name().unwrap_or("<unnamed>"));
                PANICS.lock().unwrap_or_else(|e| e.into_inner()).push(message);
            } else {
                default(info);
            }
        }));
    });
}

/// The panics' messages kept since the last call, with where each happened.
pub fn take_panics() -> Vec<String> {
    std::mem::take(&mut *PANICS.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Leave the full screen for a program that takes the terminal itself (an editor, a question asked in it), and come
/// back once *f* returns; the screen must then be drawn again. The editor may have left the alternate screen itself.
pub fn suspended<T>(f: impl FnOnce() -> T) -> T {
    appearance::close();
    let mut out = io::stdout();
    let _ = write!(out, "\x1b[0m{MOUSE_OFF}{LEAVE}");
    let _ = out.flush();
    let _ = terminal::disable_raw_mode();
    let result = f();
    let _ = terminal::enable_raw_mode();
    let _ = write!(out, "{ENTER}");
    mouse(mouse_enabled());
    let _ = out.flush();
    appearance::refresh();
    drawn_over();
    result
}

/// Wait on a shell command with the rest of the conversation still visible. Dropping a command before it
/// completes stops just its process group. No lock on the renderer or the message queue spans this wait.
pub fn wait_shell(
    log: Option<&ScreenLog>,
    label: &str,
    command: &mut crate::inputs::Shell,
) -> io::Result<Option<(i32, String)>> {
    let mut screen = FullScreen::over();
    let start = Instant::now();
    let mut whole = false;
    let mut paint_at = start;
    loop {
        if let Some(out) = command.poll()? {
            return Ok(Some(out));
        }
        let Some(log) = log else {
            let mut fds = [nix::poll::PollFd::new(command.pipe_fd(), nix::poll::PollFlags::POLLIN)];
            let _ = nix::poll::poll(&mut fds, nix::poll::PollTimeout::from(10u16));
            continue;
        };
        if Instant::now() >= paint_at {
            let (width, height) = screen.size();
            let keep = if whole { height.saturating_sub(6).max(3) } else { 5 };
            let (total, tail_lines) = command.tail_lines(keep);
            let mut frame = waiting_lines(label, start.elapsed(), total, &tail_lines, keep, width);
            log.reflow(width);
            frame.cursor = (0, 0);
            screen.draw_composed(log, &frame, (width, height))?;
            paint_at = Instant::now() + Duration::from_millis(110);
        }
        match screen.key(Some(Duration::from_millis(16)))? {
            Some(Key::Esc | Key::CtrlC | Key::CtrlD) => return Ok(None),
            Some(Key::Expand) => {
                whole = !whole;
                paint_at = Instant::now();
            }
            Some(Key::Redraw) => paint_at = Instant::now(),
            _ => {}
        }
    }
}

fn waiting_lines(label: &str, elapsed: Duration, total: usize, lines: &[String], keep: usize, width: usize) -> Frame {
    let icon = ['◜', '◠', '◝', '◞', '◡', '◟'][(elapsed.as_millis() as usize / 125) % 6];
    let title = format!(" {} {label}", paint("36", &icon.to_string()));
    let time = crate::render::duration(elapsed.as_secs_f64());
    let hint = format!("  {time} · esc to stop waiting · ctrl+o all of it");
    let mut rows = vec![title + &paint("2", &hint)];
    let start = if total > keep { total - keep + 1 } else { 0 };
    let pipe = paint("rule", "   │ ");
    let shown = if start > 0 {
        rows.push(pipe.clone() + &paint("2", &format!("… +{start} lines")));
        &lines[lines.len().saturating_sub(keep - 1)..]
    } else {
        lines
    };
    for line in shown {
        let cleaned = crate::util::clean_cow(line);
        let expanded = crate::rich::expand_tabs_str(&cleaned, 4);
        let body = fit(&expanded, width.saturating_sub(6).max(10));
        rows.push(pipe.clone() + &paint("2", &body));
    }
    Frame { rows, cursor: (0, 0) }
}

#[cfg(test)]
fn waiting(label: &str, elapsed: Duration, tail: &str, whole: bool, width: usize, height: usize) -> Frame {
    let lines: Vec<String> = tail.trim_end_matches('\n').lines().map(str::to_owned).collect();
    let keep = if whole { height.saturating_sub(6).max(3) } else { 5 };
    let tail_slice = &lines[lines.len().saturating_sub(keep)..];
    waiting_lines(label, elapsed, lines.len(), tail_slice, keep, width)
}

/// An external editor has the terminal to itself. Suspending in this interval would leave the screen half-drawn.
pub fn editor(command: &mut std::process::Command) -> io::Result<std::process::ExitStatus> {
    let stdin = io::stdin();
    let _keys = disable_suspend(&stdin);
    command.status()
}

/// The terminal's suspend keys (Ctrl-Z, and Ctrl-Y where a suspend can wait for the next read), and the value that
/// turns a key off (`_POSIX_VDISABLE`).
#[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd"))]
const SUSPEND: (&[usize], libc::cc_t) = (&[libc::VSUSP, libc::VDSUSP], 0xff);
#[cfg(not(any(target_os = "macos", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd")))]
const SUSPEND: (&[usize], libc::cc_t) = (&[libc::VSUSP], 0);

/// A non-terminal has no suspend keys. Otherwise restore them even if the editor panics.
fn disable_suspend(fd: &impl std::os::fd::AsFd) -> Option<crate::platform::TerminalSettings<'_>> {
    crate::platform::TerminalSettings::change(fd.as_fd(), |t| {
        let (keys, off) = SUSPEND;
        for &key in keys {
            t.control_chars[key] = off;
        }
    })
    .ok()
}

/// The picker on the full screen, the log above it, until the person chooses or backs out.
pub fn pick_over(log: &ScreenLog, p: &mut Picker) -> io::Result<Option<String>> {
    let mut screen = FullScreen::over();
    let chosen = loop {
        let (width, height) = screen.size();
        log.reflow(width);
        screen.draw_composed(log, &picker_frame(p, width), (width, height))?;
        let Some(key) = screen.key(None)? else { continue };
        match p.handle(key) {
            Pick::Edit => continue,
            Pick::Chosen(v) => break Some(v),
            Pick::Cancel => break None,
        }
    };
    drawn_over();
    Ok(chosen)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(input: &mut Input, text: &str) {
        for c in text.chars() {
            input.handle(Key::Char(c), Instant::now());
        }
    }

    fn plain(s: &str) -> String {
        regex::Regex::new("\x1b\\[[0-9;]*m").unwrap().replace_all(s, "").into_owned()
    }

    fn footer() -> Footer {
        Footer { model: "claude-opus-5-5 · high".into(), level: Some(0.12), tail: "$0.40".into() }
    }

    #[test]
    fn the_frame_sits_at_the_bottom_and_the_text_scrolls_up_when_it_does_not_fit() {
        assert_eq!(pinned(3, 40, 4), (0, 3, 36)); // a fresh screen: the input at the bottom, a gap above
        assert_eq!(pinned(38, 40, 4), (2, 36, 36)); // the text reached the bottom: it moves up by two rows
        assert_eq!(pinned(39, 40, 50), (39, 0, 0)); // taller than the terminal: as much as fits
        assert_eq!(pinned(90, 40, 4), (3, 36, 36)); // the terminal got smaller since
    }

    #[test]
    fn the_welcome_draws_the_f_beside_the_name_slogan_and_session() {
        let lines = vec!["claude-opus-5-5 · high · anthropic".to_string(), "~/Projects".to_string()];
        let rows: Vec<String> = banner_rows("0.1.3-r1", &lines, 100).iter().map(|r| plain(r)).collect();
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0], "     ⢰⠋⢳");
        assert_eq!(rows[1], "     ⢸ ⡼      FreehandR  v0.1.3-r1");
        assert_eq!(rows[2], "     ⣼⠞⠁      Give the model a freehand!");
        assert_eq!(rows[3], "  ⣠⠴⠚⣇⣠⠤⠖⠒⠂");
        assert_eq!(rows[4], "   ⡴⢋⡇        claude-opus-5-5 · high · anthropic");
        assert_eq!(rows[5], "   ⢧⡼         ~/Projects");
        assert!(banner_rows("1", &lines, 100)[0].contains("\x1b[38;2;"), "the stroke is in colour");
        let narrow: Vec<String> = banner_rows("1", &lines, 30).iter().map(|r| plain(r)).collect();
        let expected = ["  FreehandR  v1", "  Give the model a freehand!", "  ", "  claude-opus-5-5 · high · an…"];
        assert_eq!(narrow[..4], expected.map(String::from));
        assert_eq!(narrow[4], "  ~/Projects");
    }

    #[test]
    fn narrow_banner_keeps_the_release_and_ellipsizes_long_lines_before_scrollback() {
        let lines = ["gateway · custom · effort · provider".to_owned()];
        for width in 10..50 {
            let rows = banner_rows("0.1.5-r1 (Rust)", &lines, width);
            assert!(rows.iter().all(|r| width_of(&plain(r)) <= width), "columns = {width}");
        }
        let rows = banner_rows("0.1.5-r1 (Rust)", &lines, 34);
        assert!(plain(&rows[1]).ends_with("FreehandR  v0.1.5-r1"));
        assert!(plain(&rows[2]).ends_with("Give the model a fr…"));
    }

    #[test]
    fn the_spectrum_runs_from_the_first_stop_to_the_last() {
        assert_eq!(ramp(0.0), (0xFF, 0xC4, 0x2E));
        assert_eq!(ramp(1.0), (0x22, 0xC3, 0xF3));
        assert_eq!(ramp(0.5 / 7.0), (0xFF, 0xA7, 0x2C)); // halfway between the first two stops
    }

    #[test]
    fn the_welcome_lines_give_up_extras_and_keep_the_end_of_a_long_folder() {
        let parts = vec!["model-x".to_string(), "high".to_string()];
        let extra = vec!["anthropic".to_string()];
        assert_eq!(about_line(&parts, &extra, 80), "model-x · high · anthropic");
        assert_eq!(about_line(&parts, &extra, 20), "model-x · high");
        assert_eq!(short_place("/Users/me/code/app", Some("/Users/me"), 80), "~/code/app");
        assert_eq!(short_place("/Users/meme/app", Some("/Users/me"), 80), "/Users/meme/app");
        assert_eq!(short_place("/very/long/path/to/project", None, 10), "…o/project");
    }

    const COMMANDS: &[(&str, &str)] = &[
        ("/new", "start a new session"),
        ("/resume", "switch to an earlier session"),
        ("/rename", "give this session a title"),
        ("/model", "switch the model"),
        ("/help", "commands and keys"),
    ];

    fn names(input: &Input) -> Vec<&str> {
        input.menu().iter().map(|&i| input.commands[i].0.as_str()).collect()
    }

    #[test]
    fn a_slash_opens_the_command_menu_and_typing_narrows_it() {
        let mut input = Input::new(vec![]).with_commands(COMMANDS);
        assert!(!input.menu_visible());
        keys(&mut input, "/");
        assert_eq!(names(&input), vec!["/new", "/resume", "/rename", "/model", "/help"]);
        keys(&mut input, "re");
        assert_eq!(names(&input), vec!["/resume", "/rename"]);
        keys(&mut input, "n");
        assert_eq!(names(&input), vec!["/rename"]);
        let mut inside = Input::new(vec![]).with_commands(COMMANDS);
        keys(&mut inside, "/el"); // inside /model and /help
        assert_eq!(names(&inside), vec!["/model", "/help"]);
        keys(&mut inside, "p me");
        assert!(!inside.menu_visible(), "a space ends the command's name");
    }

    #[test]
    fn enter_in_the_menu_runs_the_marked_command() {
        let mut input = Input::new(vec![]).with_commands(COMMANDS);
        keys(&mut input, "/m");
        assert_eq!(input.handle(Key::Enter, Instant::now()), Outcome::Submit("/model".into()));
        keys(&mut input, "/");
        input.handle(Key::Down, Instant::now());
        input.handle(Key::Down, Instant::now());
        input.handle(Key::Up, Instant::now());
        assert_eq!(input.handle(Key::Enter, Instant::now()), Outcome::Submit("/resume".into()));
        keys(&mut input, "/");
        input.handle(Key::Up, Instant::now()); // from the first row up goes round to the last
        assert_eq!(input.handle(Key::Enter, Instant::now()), Outcome::Submit("/help".into()));
    }

    #[test]
    fn a_command_that_needs_a_name_waits_for_it_after_enter() {
        let mut input = Input::new(vec![]).with_commands(COMMANDS);
        keys(&mut input, "/ren");
        assert_eq!(input.handle(Key::Enter, Instant::now()), Outcome::Edit);
        assert_eq!(input.text, "/rename ");
        assert!(!input.menu_visible());
        keys(&mut input, "Parser fix");
        assert_eq!(input.handle(Key::Enter, Instant::now()), Outcome::Submit("/rename Parser fix".into()));
    }

    #[test]
    fn tab_completes_and_esc_closes_the_menu_until_the_next_key() {
        let mut input = Input::new(vec![]).with_commands(COMMANDS);
        keys(&mut input, "/he");
        input.handle(Key::Tab, Instant::now());
        assert_eq!((input.text.as_str(), input.at), ("/help", 5));
        assert!(!input.menu_visible());
        input.handle(Key::Backspace, Instant::now());
        assert!(input.menu_visible());
        input.handle(Key::Esc, Instant::now());
        assert!(!input.menu_visible());
        assert_eq!(input.handle(Key::Enter, Instant::now()), Outcome::Submit("/hel".into())); // as typed
        input.handle(Key::Up, Instant::now());
        assert_eq!(input.text, "/hel", "without the menu Up goes through the history");
    }

    #[test]
    fn the_menu_replaces_the_footer_and_marks_the_row_enter_takes() {
        let mut input = Input::new(vec![]).with_commands(COMMANDS);
        keys(&mut input, "/");
        input.handle(Key::Down, Instant::now());
        let rows: Vec<String> =
            input_frame(&input, 80, &footer(), Instant::now()).rows.iter().map(|r| plain(r)).collect();
        assert_eq!(rows.len(), 4 + COMMANDS.len());
        assert!(rows[4].starts_with("   /new      start a new session"), "{}", rows[4]);
        assert!(rows[5].starts_with(" ❯ /resume   switch to an earlier session"), "{}", rows[5]);
        assert!(!rows.iter().any(|r| r.contains("? for shortcuts")));
    }

    #[test]
    fn a_long_menu_shows_eight_rows_and_where_the_mark_is() {
        let many: Vec<(String, String)> = (0..12).map(|i| (format!("/c{i:02}"), String::new())).collect();
        let mut input = Input::new(vec![]);
        input.commands = many;
        keys(&mut input, "/");
        for _ in 0..10 {
            input.handle(Key::Down, Instant::now());
        }
        let rows: Vec<String> =
            input_frame(&input, 80, &footer(), Instant::now()).rows.iter().map(|r| plain(r)).collect();
        assert_eq!(rows.len(), 4 + MENU_ROWS + 1);
        assert!(rows.iter().any(|r| r.starts_with(" ❯ /c10")));
        assert_eq!(rows.last().unwrap(), "   11 of 12 · ↑↓ for more");
    }

    #[test]
    fn ctrl_c_on_an_empty_input_asks_once_then_quits() {
        let mut input = Input::new(vec![]);
        let t0 = Instant::now();
        assert_eq!(input.handle(Key::CtrlC, t0), Outcome::Edit);
        assert_eq!(input.flash_text(t0), Some(AGAIN));
        assert_eq!(input.handle(Key::CtrlC, t0 + Duration::from_millis(500)), Outcome::Quit);
    }

    #[test]
    fn a_second_ctrl_c_after_the_note_is_gone_asks_again() {
        let mut input = Input::new(vec![]);
        let t0 = Instant::now();
        input.handle(Key::CtrlC, t0);
        let later = t0 + Duration::from_secs(2);
        assert_eq!(input.flash_text(later), None);
        assert_eq!(input.handle(Key::CtrlC, later), Outcome::Edit);
        assert_eq!(input.handle(Key::CtrlC, later + Duration::from_millis(100)), Outcome::Quit);
    }

    #[test]
    fn ctrl_c_clears_written_text_and_does_not_quit() {
        let mut input = Input::new(vec![]);
        keys(&mut input, "half a thought");
        let t0 = Instant::now();
        assert_eq!(input.handle(Key::CtrlC, t0), Outcome::Edit);
        assert_eq!(input.text, "");
        assert_eq!(input.flash_text(t0), Some("Cleared · ↑ brings it back"));
        assert_eq!(input.handle(Key::CtrlC, t0), Outcome::Edit); // the first press on the empty input only asks
    }

    #[test]
    fn ctrl_d_quits_only_on_an_empty_input() {
        let mut input = Input::new(vec![]);
        keys(&mut input, "ab");
        input.handle(Key::Home, Instant::now());
        assert_eq!(input.handle(Key::CtrlD, Instant::now()), Outcome::Edit);
        assert_eq!(input.text, "b");
        input.handle(Key::CtrlD, Instant::now());
        assert_eq!(input.handle(Key::CtrlD, Instant::now()), Outcome::Quit);
    }

    #[test]
    fn question_mark_toggles_the_shortcuts_only_on_an_empty_input() {
        let mut input = Input::new(vec![]);
        input.handle(Key::Char('?'), Instant::now());
        assert!(input.help);
        assert_eq!(input.text, "");
        input.handle(Key::Esc, Instant::now());
        assert!(!input.help);
        keys(&mut input, "why?");
        assert!(!input.help);
        assert_eq!(input.text, "why?");
    }

    #[test]
    fn typing_closes_the_shortcuts_and_keeps_the_key() {
        let mut input = Input::new(vec![]);
        input.handle(Key::Char('?'), Instant::now());
        keys(&mut input, "h");
        assert!(!input.help);
        assert_eq!(input.text, "h");
    }

    #[test]
    fn enter_sends_and_remembers_the_message_but_not_a_blank_one() {
        let mut input = Input::new(vec![]);
        assert_eq!(input.handle(Key::Enter, Instant::now()), Outcome::Edit);
        keys(&mut input, "   ");
        assert_eq!(input.handle(Key::Enter, Instant::now()), Outcome::Edit);
        keys(&mut input, "fix it");
        assert_eq!(input.handle(Key::Enter, Instant::now()), Outcome::Submit("fix it".into()));
        assert_eq!(input.text, "");
        assert_eq!(input.history, vec!["fix it".to_string()]);
    }

    #[test]
    fn alt_enter_and_a_pasted_text_add_lines_instead_of_sending() {
        let mut input = Input::new(vec![]);
        keys(&mut input, "one");
        assert_eq!(input.handle(Key::NewLine, Instant::now()), Outcome::Edit);
        input.handle(Key::Paste("two\nthree".into()), Instant::now());
        assert_eq!(input.handle(Key::Enter, Instant::now()), Outcome::Submit("one\ntwo\nthree".into()));
    }

    #[test]
    fn up_and_down_walk_the_history_and_bring_back_the_draft() {
        let mut input = Input::new(vec!["first".into(), "second".into()]);
        keys(&mut input, "draft");
        input.handle(Key::Up, Instant::now());
        assert_eq!(input.text, "second");
        input.handle(Key::Up, Instant::now());
        assert_eq!(input.text, "first");
        input.handle(Key::Up, Instant::now());
        assert_eq!(input.text, "first");
        input.handle(Key::Down, Instant::now());
        input.handle(Key::Down, Instant::now());
        assert_eq!(input.text, "draft");
        assert_eq!(input.at, 5);
    }

    #[test]
    fn up_moves_between_the_lines_of_a_long_message_before_the_history() {
        let mut input = Input::new(vec!["old".into()]);
        input.handle(Key::Paste("abcdef\nxy".into()), Instant::now());
        input.handle(Key::Up, Instant::now());
        assert_eq!((input.text.as_str(), input.at), ("abcdef\nxy", 2));
        input.handle(Key::Up, Instant::now());
        assert_eq!(input.text, "old");
    }

    #[test]
    fn editing_keys_work_on_multibyte_text() {
        let mut input = Input::new(vec![]);
        keys(&mut input, "привет мир");
        input.handle(Key::WordBack, Instant::now());
        assert_eq!(input.text, "привет ");
        input.handle(Key::Backspace, Instant::now());
        input.handle(Key::Left, Instant::now());
        input.handle(Key::Backspace, Instant::now());
        assert_eq!(input.text, "привт");
        input.handle(Key::ToEnd, Instant::now());
        assert_eq!(input.text, "прив");
        input.handle(Key::ToStart, Instant::now());
        assert_eq!(input.text, "");
    }

    #[test]
    fn alt_p_asks_for_the_model_picker() {
        let mut input = Input::new(vec![]);
        assert_eq!(input.handle(Key::Model, Instant::now()), Outcome::Model);
        let alt_p = Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT));
        assert_eq!(key_of(&alt_p), Some(Key::Model));
        let ctrl_c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(key_of(&ctrl_c), Some(Key::CtrlC));
        let shift_enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(key_of(&shift_enter), Some(Key::NewLine));
        assert_eq!(key_of(&Event::Paste("a\r\nb".into())), Some(Key::Paste("a\nb".into())));
    }

    #[test]
    fn the_frame_puts_the_input_between_two_rules_and_the_model_in_the_footer() {
        let mut input = Input::new(vec![]);
        keys(&mut input, "hello");
        let f = input_frame(&input, 80, &footer(), Instant::now());
        let rows: Vec<String> = f.rows.iter().map(|r| plain(r)).collect();
        assert_eq!(rows[0], ""); // the line above: the activity while the model works
        assert_eq!(rows[1], "─".repeat(80));
        assert_eq!(rows[2], "› hello");
        assert_eq!(rows[3], "─".repeat(80));
        assert_eq!(rows[4], expand("  claude-opus-5-5 · high   ? for shortcuts  context [13]  12%   $0.40  "));
        assert_eq!(f.cursor, (2, 7));
    }

    #[test]
    fn the_input_uses_the_last_column_and_wraps_both_placeholders() {
        let mut input = Input::new(vec![]);
        let frame = |input: &Input, width| input_frame(input, width, &footer(), Instant::now());
        let f = frame(&input, 36);
        assert_eq!(plain(&f.rows[2]), "› Ask anything · / commands · @ file");
        assert_eq!(plain(&f.rows[3]), "  s");
        assert_eq!(f.cursor, (2, 2));
        let f = frame(&input, 37);
        assert_eq!(plain(&f.rows[2]), format!("› {PLACEHOLDER}"));
        assert_eq!(f.rows.len(), 6);
        input.busy = true;
        let f = frame(&input, 36);
        assert_eq!(plain(&f.rows[5]), "  before its next step");
        input.busy = false;
        input.set("x".repeat(34));
        assert_eq!(frame(&input, 36).cursor, (3, 2));
        input.set("!!".to_owned() + &"x".repeat(67));
        assert_eq!(frame(&input, 36).cursor, (4, 2));
    }

    #[test]
    fn long_drafts_scroll_with_the_cursor_inside_twelve_rows() {
        let mut input = Input::new(vec![]);
        input.set((1..=14).map(|n| format!("line {n:02}")).collect::<Vec<_>>().join("\n"));
        let frame = |input: &Input| input_frame(input, 46, &footer(), Instant::now());
        let f = frame(&input);
        assert_eq!(f.rows.len(), 16);
        assert_eq!(f.cursor, (13, 9));
        assert_eq!(plain(&f.rows[2]), "  line 03");
        input.vertical(true);
        assert_eq!(frame(&input).cursor, (12, 9));
        input.at = 0;
        assert_eq!(plain(&frame(&input).rows[2]), "› line 01");
        input.height = 10;
        assert!(frame(&input).rows.len() <= 10);
    }

    #[test]
    fn an_empty_input_shows_the_placeholder_and_the_cursor_at_its_start() {
        let f = input_frame(&Input::new(vec![]), 80, &footer(), Instant::now());
        assert_eq!(plain(&f.rows[2]), format!("› {PLACEHOLDER}"));
        assert_eq!(f.cursor, (2, 2));
    }

    /// *s* with `{n}` read as n spaces and `[n]` as n cells of the context bar.
    fn expand(s: &str) -> String {
        let re = regex::Regex::new(r"\{(\d+)\}|\[(\d+)\]").unwrap();
        re.replace_all(s, |c: &regex::Captures| match (c.get(1), c.get(2)) {
            (Some(n), _) => " ".repeat(n.as_str().parse().unwrap()),
            (_, Some(n)) => "━".repeat(n.as_str().parse().unwrap()),
            _ => unreachable!(),
        })
        .into_owned()
    }

    #[test]
    fn the_footer_gives_things_up_in_the_order_python_does() {
        // What Python's InputArea._footer drew for these footers (upstream 1abb49f), cut at the edge of the row: the
        // width, the share of the context window, the cost, what was just said, and the row
        let cases = [
            (80, Some(0.12), "$0.40", None, "  claude-opus-5-5 · high   ? for shortcuts  context [13]  12%   $0.40  "),
            (100, Some(0.002), "", None, "  claude-opus-5-5 · high   ? for shortcuts   context [40]   0%  "),
            (120, None, "", None, "  claude-opus-5-5 · high   ? for shortcuts{78}"),
            (45, Some(0.12), "$0.40", None, "  claude-opus-5-5 · high{8}12% context  "),
            (30, Some(0.12), "$0.40", None, "  claude-opus-5-5 · high{6}"),
            (
                80,
                Some(0.12),
                "$0.40",
                Some("Press Ctrl-C again to quit"),
                "  claude-opus-5-5 · high   Press Ctrl-C again to quit{6}12% context   $0.40  ",
            ),
            (72, Some(1.0), "$12.34", None, "  claude-opus-5-5 · high   ? for shortcuts{7}100% context   $12.34  "),
            (20, Some(0.12), "$0.40", None, "  claude-opus-5-5…  "),
            (20, Some(0.12), "$0.40", Some("Press Ctrl-C again to quit"), "  Press Ctrl-C again"),
            (100, Some(0.025), "", None, "  claude-opus-5-5 · high   ? for shortcuts   context [40]   2%  "),
            (
                140,
                Some(0.5),
                "$1.00",
                None,
                "  claude-opus-5-5 · high   ? for shortcuts{27}context [48]  50%   $1.00  ",
            ),
            (71, Some(0.3), "", None, "  claude-opus-5-5 · high   ? for shortcuts{16}30% context  "),
            (60, None, "$0.40", None, "  claude-opus-5-5 · high   ? for shortcuts{11}$0.40  "),
        ];
        for (width, level, tail, flash, want) in cases {
            let footer = Footer { model: "claude-opus-5-5 · high".into(), level, tail: tail.into() };
            let hint = flash.map_or_else(|| piece("2", "? for shortcuts"), |txt| piece("33", txt));
            let (row, _) = footer_row(&footer, &[hint], flash.is_some(), width, "wide", false);
            assert_eq!(plain(&row), expand(want), "width {width}, {level:?}, {tail:?}, {flash:?}");
        }
    }

    #[test]
    fn the_footer_says_where_its_bar_is_and_leaves_its_place_empty_while_a_slam_plays() {
        let footer = Footer { model: "claude-opus-5-5 · high".into(), level: Some(0.12), tail: "$0.40".into() };
        let hint = [piece("2", "? for shortcuts")];
        let (row, (col, n)) = footer_row(&footer, &hint, false, 80, "wide", false);
        let row = plain(&row);
        let first = row.find('━').unwrap();
        assert_eq!((width_of(&row[..first]), n), (col, 13));
        let (playing, at) = footer_row(&footer, &hint, false, 80, "wide", true);
        assert_eq!(at, (col, n));
        assert_eq!(plain(&playing), expand("  claude-opus-5-5 · high   ? for shortcuts  context {18}   $0.40  "));
        // no room for a bar: the stage's bar is 12 cells
        let narrow = Footer { tail: String::new(), ..footer };
        assert_eq!(footer_row(&narrow, &hint, false, 45, "wide", false).1 .1, 12);
    }

    #[test]
    fn the_bar_and_its_percentage_are_drawn_as_python_draws_them() {
        // the fill in the accent, the track in the rule's colour, the percentage dim, as meter.footer paints them
        let accent = meter::DARK.accent.to_lowercase();
        let filled = |level: f64, n: usize| {
            let cells = meter::footer(level, n, &meter::DARK, "wide");
            cells[..n].iter().filter(|c| c.fg.as_deref() == Some(accent.as_str())).count()
        };
        let footer = Footer { model: "m".into(), level: Some(0.5), tail: String::new() };
        let (row, _) = footer_row(&footer, &[], false, 100, "wide", false);
        assert!(row.contains("\x1b[38;2;164;139;255m━") && row.contains("\x1b[38;2;85;85;92m━"), "{row:?}");
        // (share, cells, cells filled), from Python's meter.footer for its default wide bar
        for (level, n, want) in [
            (0.12, 13, 2),
            (0.002, 40, 0),
            (0.005, 40, 1),
            (0.0125, 40, 1),
            (0.025, 40, 1),
            (0.5, 48, 24),
            (1.0, 16, 16),
            (0.0, 16, 0),
            (0.49, 10, 5),
            (0.04, 12, 1),
            (0.99, 24, 24),
            (0.3, 8, 2),
            (0.03125, 16, 1),
            (0.09375, 16, 2),
            (0.15625, 16, 3),
            (0.46875, 16, 8),
            (0.53125, 16, 9),
            (0.96875, 16, 16),
            (0.0125, 40, 1),
            (0.0375, 40, 2),
            (0.0625, 40, 3),
            (0.1875, 40, 8),
            (0.5125, 40, 21),
            (0.9875, 40, 40),
            (0.0049, 40, 0),
            (0.005, 40, 1),
        ] {
            assert_eq!(filled(level, n), want, "{level} of {n}");
        }
        // (columns, cells), from meter.bar_width
        for (columns, cells) in
            [(0, 0), (71, 0), (72, 16), (89, 16), (90, 24), (99, 24), (100, 40), (139, 40), (140, 48), (300, 48)]
        {
            assert_eq!(meter::bar_width(columns, "wide"), cells, "{columns}");
        }
        // (share, percentage), from Python's round(level * 100)
        for (level, pct) in [(0.025, 2), (0.125, 12), (0.135, 14), (0.005, 0), (0.015, 2), (0.995, 100)] {
            assert_eq!(percent(level), pct, "{level}");
        }
    }

    // tests/test_terminal.py: test_the_activity_line_names_the_running_command_and_times_it
    #[test]
    fn the_activity_line_names_the_running_command_and_times_it() {
        let rows = |d: &Doing, queued: &[&str]| {
            let queued: Vec<String> = queued.iter().map(|q| q.to_string()).collect();
            let rows = busy_rows(&activity_rows(d, 1.0, 60), &queued, 60);
            rows[1..rows.len() - 1].iter().map(|r| plain(r)).collect::<Vec<_>>()
        };
        let command = Some(("pytest -q tests\necho done".to_string(), 8.0, vec![]));
        let mut d = Doing { doing: "Running".into(), elapsed: 75.0, command, ..Doing::default() };
        assert_eq!(
            rows(&d, &["also look at the docs"]),
            [
                " ● Running…  1m 15s · esc to interrupt",
                " │  $ pytest -q tests · 8s", // which command, for how long
                " │  ↳ also look at the docs · at the next step",
            ]
        );
        d.command = Some((format!("python3 {}", "x".repeat(200)), 8.0, vec!["a\tb\x1b[31mred".into(), "y".repeat(90)]));
        let long = rows(&d, &[]);
        assert!(long.iter().all(|line| width_of(line) <= 60), "{long:?}");
        assert_eq!(long[2], " │    a   bred"); // the tail of what it has written so far, as text
        d.command = None;
        (d.doing, d.chars) = ("Clarifying the task".into(), 4800);
        assert_eq!(rows(&d, &[]), [" ● Clarifying the task…  1m 15s · ↓ 1.2k tokens"]); // no room for the key
        d.doing = "Working out which of the three failing tests share a cause and which do not".into();
        let cut = &rows(&d, &[])[0];
        assert!(cut.starts_with(" ● Working out which of the three failing tests") && cut.ends_with("…  1m 15s"));
        assert!(!cut.contains("……") && width_of(cut) <= 60, "{cut}");
        (d.doing, d.stopping) = ("Stopping".into(), true);
        assert_eq!(rows(&d, &[])[0], " ● Stopping…  1m 15s · ↓ 1.2k tokens");
        // the dot breathes in the accent: at the top of a breath, and at the bottom of one
        let dot = |now: f64| activity_rows(&d, now, 60)[0].split(" ● ").next().unwrap().to_string();
        let (top, bottom) = (meter::tint("#9C9CA1", "#A48BFF", 1.0, 0.0), meter::tint("#9C9CA1", "#A48BFF", 0.35, 0.0));
        let sgr = |hex: &str| meter::Cell::fg('x', hex).sgr();
        assert_eq!(dot(meter::BREATH / 4.0), format!("\x1b[{}m", sgr(&top)));
        assert_eq!(dot(meter::BREATH * 3.0 / 4.0), format!("\x1b[{}m", sgr(&bottom)));
    }

    #[test]
    fn the_ctrl_c_note_takes_the_hint_place_in_the_footer() {
        let mut input = Input::new(vec![]);
        let t0 = Instant::now();
        input.handle(Key::CtrlC, t0);
        let row = plain(&input_frame(&input, 80, &footer(), t0).rows[4]);
        assert!(row.contains(AGAIN) && !row.contains("? for shortcuts"), "{row}");
    }

    #[test]
    fn the_shortcuts_replace_the_footer() {
        let mut input = Input::new(vec![]);
        input.handle(Key::Char('?'), Instant::now());
        let f = input_frame(&input, 120, &footer(), Instant::now());
        let text: String = f.rows[4..].iter().map(|r| plain(r) + "\n").collect();
        assert!(!text.contains("? for shortcuts"));
        for (key, what) in SHORTCUTS {
            assert!(text.contains(key) && text.contains(what), "{key} missing in\n{text}");
        }
        assert!(f.rows.len() - 4 < SHORTCUTS.len()); // in columns at this width
        assert!(f.rows.iter().all(|r| width_of(&plain(r)) <= 120));
    }

    #[test]
    fn long_text_wraps_and_the_cursor_follows() {
        let (rows, cursor) = wrap("abcdefgh", 8, 5, 0);
        assert_eq!(rows, vec!["abcde", "fgh"]);
        assert_eq!(cursor, (1, 3));
        let (rows, cursor) = wrap("abcde", 5, 5, 0);
        assert_eq!(rows, vec!["abcde", ""]);
        assert_eq!(cursor, (1, 0));
        let (rows, cursor) = wrap("ab\ncd", 2, 5, 0);
        assert_eq!(rows, vec!["ab", "cd"]);
        assert_eq!(cursor, (0, 2));
        let (rows, cursor) = wrap("日本語", 6, 4, 0); // two cells a character; byte 6 is before 語
        assert_eq!(rows, vec!["日本", "語"]);
        assert_eq!(cursor, (1, 0));
    }

    fn models() -> Picker {
        let items = vec![
            ("claude-opus-5-5".to_string(), "Claude Opus 5.5".to_string()),
            ("claude-sonnet-5-5".to_string(), "Claude Sonnet 5.5".to_string()),
            ("claude-haiku-5-5".to_string(), "Claude Haiku 5.5".to_string()),
        ];
        Picker::new("Switch model", items, "claude-sonnet-5-5")
    }

    #[test]
    fn the_picker_starts_on_the_current_model_and_moves_with_the_arrows() {
        let mut p = models();
        assert_eq!(p.at, 1);
        p.handle(Key::Down);
        p.handle(Key::Down);
        assert_eq!(p.handle(Key::Enter), Pick::Chosen("claude-haiku-5-5".into()));
        p.handle(Key::Up);
        p.handle(Key::Up);
        p.handle(Key::Up);
        assert_eq!(p.handle(Key::Enter), Pick::Chosen("claude-opus-5-5".into()));
        assert_eq!(p.handle(Key::Esc), Pick::Cancel);
        assert_eq!(p.handle(Key::CtrlC), Pick::Cancel);
    }

    #[test]
    fn typing_in_the_picker_filters_and_an_unknown_name_is_taken_as_typed() {
        let mut p = models();
        for c in "haiku".chars() {
            p.handle(Key::Char(c));
        }
        assert_eq!(p.visible(), vec![2]);
        assert_eq!(p.handle(Key::Enter), Pick::Chosen("claude-haiku-5-5".into()));
        p.handle(Key::ToStart);
        for c in "my-model".chars() {
            p.handle(Key::Char(c));
        }
        assert!(p.visible().is_empty());
        let shown: String = picker_frame(&p, 80).rows.iter().map(|r| plain(r) + "\n").collect();
        assert!(shown.contains("enter uses \"my-model\""), "{shown}");
        assert_eq!(p.handle(Key::Enter), Pick::Chosen("my-model".into()));
    }

    #[test]
    fn the_picker_frame_marks_the_row_enter_takes_and_the_current_model() {
        let p = models();
        let rows: Vec<String> = picker_frame(&p, 80).rows.iter().map(|r| plain(r)).collect();
        assert!(rows[1].starts_with("  Switch model"));
        assert!(rows[2].starts_with("     claude-opus-5-5"), "{}", rows[2]);
        assert!(rows[3].starts_with(" ❯ ✓ claude-sonnet-5-5"), "{}", rows[3]);
        assert!(rows[3].contains("Claude Sonnet 5.5"));
    }

    #[test]
    fn a_long_list_scrolls_around_the_marked_row() {
        let items = (0..30).map(|i| (format!("m{i}"), String::new())).collect();
        let mut p = Picker::new("Switch model", items, "m25");
        let rows: Vec<String> = picker_frame(&p, 80).rows.iter().map(|r| plain(r)).collect();
        assert!(rows.iter().any(|r| r.starts_with(" ❯ ✓ m25")));
        assert!(rows.iter().any(|r| r.contains("26 of 30")));
        assert_eq!(rows.len(), 2 + PICKER_ROWS + 2);
        p.handle(Key::Down);
        assert_eq!(p.handle(Key::Enter), Pick::Chosen("m26".into()));
    }

    /// What a person typed can hold a secret: the history is the owner's alone, as rustyline kept it, even when an
    /// older file was readable by others.
    #[test]
    fn the_history_file_is_readable_only_by_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("home").join("history.txt");
        write_history(&path, &["export TOKEN=secret".to_string()], 10).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_history(&path, &["again".to_string()], 10).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(load_history(&std::fs::read_to_string(&path).unwrap()), vec!["again".to_string()]);
    }

    #[test]
    fn history_round_trips_and_reads_what_rustyline_wrote() {
        // rustyline's save_history changes the process's umask for a moment, which breaks tests that create folders
        // at the same time: its file format is written out here instead.
        let written_by_rustyline = "#V2\none\nback\\\\slash\ntwo\\nlines\n";
        let entries = load_history(written_by_rustyline);
        assert_eq!(entries, vec!["one".to_string(), "back\\slash".to_string(), "two\nlines".to_string()]);
        assert_eq!(save_history(&entries, 10), written_by_rustyline);
        assert_eq!(load_history("plain\nlines\n"), vec!["plain".to_string(), "lines".to_string()]);

        let mine = vec!["a\nb".to_string(), "c\\n".to_string(), "d".to_string()];
        assert_eq!(load_history(&save_history(&mine, 2)), mine[1..].to_vec());
        assert_eq!(load_history(&save_history(&mine, 10)), mine);

        use rustyline::history::History;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.txt");
        std::fs::write(&path, save_history(&mine, 10)).unwrap();
        let mut ed = rustyline::DefaultEditor::new().unwrap();
        ed.load_history(&path).unwrap();
        assert_eq!(ed.history().len(), 3);
        assert_eq!(ed.history().get(0, rustyline::history::SearchDirection::Forward).unwrap().unwrap().entry, "a\nb");
    }

    // ---- while the model works (tests/test_tui_details.py, test_tui_fixes.py) ---------------------------------- //

    fn busy(queued: &[&str]) -> Input {
        let mut input = Input::new(vec!["sent before".into()]);
        input.busy = true;
        input.queued = queued.iter().map(|q| q.to_string()).collect();
        input
    }

    #[test]
    fn while_the_model_works_ctrl_c_and_esc_stop_it_and_keep_what_is_typed() {
        let mut input = busy(&[]);
        keys(&mut input, "next");
        assert_eq!(input.handle(Key::CtrlC, Instant::now()), Outcome::Stop);
        assert_eq!(input.handle(Key::Esc, Instant::now()), Outcome::Stop);
        assert_eq!(input.text, "next");
        assert_eq!(input.handle(Key::Enter, Instant::now()), Outcome::Submit("next".into()));
        // the session queues it
    }

    #[test]
    fn esc_closes_the_menu_or_the_shortcuts_before_it_stops_the_model() {
        let mut input = busy(&[]).with_commands(&[("/help", "commands and keys")]);
        keys(&mut input, "/");
        assert!(input.menu_visible());
        assert_eq!(input.handle(Key::Esc, Instant::now()), Outcome::Edit);
        assert!(!input.menu_visible());
        input.handle(Key::Backspace, Instant::now());
        input.handle(Key::Char('?'), Instant::now());
        assert!(input.help);
        assert_eq!(input.handle(Key::Esc, Instant::now()), Outcome::Edit);
        assert!(!input.help);
        assert_eq!(input.handle(Key::Esc, Instant::now()), Outcome::Stop);
    }

    #[test]
    fn ctrl_d_while_the_model_works_asks_in_a_flash_then_stops_it_and_quits() {
        let mut input = busy(&[]);
        let t0 = Instant::now();
        assert_eq!(input.handle(Key::CtrlD, t0), Outcome::Edit);
        assert_eq!(input.flash_text(t0), Some(STILL_WORKING));
        assert_eq!(input.handle(Key::CtrlD, t0 + Duration::from_secs(1)), Outcome::Quit);
        // after the note has gone, the next one asks again
        let mut input = busy(&[]);
        input.handle(Key::CtrlD, t0);
        assert_eq!(input.handle(Key::CtrlD, t0 + Duration::from_secs(4)), Outcome::Edit);
        // with text it deletes, as it does between turns
        keys(&mut input, "ab");
        input.handle(Key::Home, t0);
        assert_eq!(input.handle(Key::CtrlD, t0), Outcome::Edit);
        assert_eq!(input.text, "b");
    }

    #[test]
    fn alt_p_while_the_model_works_says_when_it_can() {
        let mut input = busy(&[]);
        let t0 = Instant::now();
        assert_eq!(input.handle(Key::Model, t0), Outcome::Edit);
        assert_eq!(input.flash_text(t0), Some(MODEL_LATER));
        assert_eq!(input.flash_text(t0 + Duration::from_millis(2100)), None);
    }

    #[test]
    fn up_on_an_empty_input_asks_for_the_last_queued_message_and_otherwise_walks_the_history() {
        let mut input = busy(&["oops, not this"]);
        assert_eq!(input.handle(Key::Up, Instant::now()), Outcome::TakeBack);
        input.put("oops, not this");
        assert_eq!((input.text.as_str(), input.at), ("oops, not this", 14));
        input.text.clear();
        input.at = 0;
        input.queued.clear();
        assert_eq!(input.handle(Key::Up, Instant::now()), Outcome::Edit);
        assert_eq!(input.text, "sent before");
    }

    #[test]
    fn messages_given_back_go_before_what_is_typed() {
        let mut input = Input::new(vec![]);
        keys(&mut input, "typed meanwhile");
        input.give_back("and then this");
        assert_eq!(input.text, "and then this\n\ntyped meanwhile");
        assert_eq!(input.at, "and then this".len());
        let mut empty = Input::new(vec![]);
        keys(&mut empty, "  ");
        empty.give_back("first\n\nsecond");
        assert_eq!(empty.text, "first\n\nsecond");
    }

    #[test]
    fn narrow_search_prefers_the_current_match_to_the_model() {
        let mut input = Input::new(vec![]);
        let now = Instant::now();
        assert!(input.navigate(&Key::Find, &ScreenLog::default(), now));
        let frame = input_frame(&input, 24, &footer(), now);
        assert!(frame.rows.last().unwrap().contains(&paint("accent", "type to search")));
    }

    #[test]
    fn queue_and_command_previews_have_a_separate_rule() {
        let busy = busy_rows(&[], &["next".into()], 100);
        assert!(busy[2].starts_with(&paint("rule", " │  ")));
        let preview = waiting("test", Duration::ZERO, "a\nb\nc\nd\ne\nf\n", false, 80, 20);
        assert!(preview.rows[1..].iter().all(|r| r.starts_with(&paint("rule", "   │ "))));
    }

    #[test]
    fn prompt_shell_rules_and_shortcut_labels_follow_the_interface_palette() {
        let mut input = Input::new(vec![]);
        keys(&mut input, "!ls");
        let f = input_frame(&input, 100, &footer(), Instant::now());
        assert!(f.rows[1].starts_with(&paint("shell", "─".repeat(100).as_str())));
        assert!(f.rows[4].contains(&paint("shell.bold", "! shell")));
        let accent = crate::theme::sgr("accent").unwrap();
        assert!(help_rows(100)[0].contains(&format!("\x1b[{accent}m/")));
        let busy = busy_rows(&[], &[], 100);
        assert_eq!(busy[0], paint("rule", " ┆"));
    }

    #[test]
    fn while_the_model_works_the_frame_shows_the_thread_the_queue_and_what_enter_does() {
        let input = busy(&["first\nmore lines", "second"]);
        let f = input_frame(&input, 80, &footer(), Instant::now());
        let rows: Vec<String> = f.rows.iter().map(|r| plain(r)).collect();
        assert_eq!(rows[0], " ┆");
        assert_eq!(rows[1], ""); // No activity until the worker reports its first step.
        assert_eq!(rows[2], " │  ↳ first · at the next step");
        assert_eq!(rows[3], " │  ↳ second · at the next step · ↑ takes it back");
        assert_eq!(rows[4], "");
        assert_eq!(rows[5], "─".repeat(80));
        assert_eq!(rows[6], format!("› {BUSY_PLACEHOLDER}"));
        assert!(rows[8].starts_with("  claude-opus-5-5 · high   enter queues a message"), "{}", rows[8]);
        assert_eq!(f.cursor, (6, 2));
        // where it does not fit the key is left out, and a long message is cut
        let long = "x".repeat(60);
        let f = input_frame(&busy(&[long.as_str()]), 40, &footer(), Instant::now());
        assert_eq!(plain(&f.rows[2]), format!(" │  ↳ {}… · at the next step", "x".repeat(12)));
        // between turns: one empty line above the input
        assert_eq!(plain(&input_frame(&Input::new(vec![]), 80, &footer(), Instant::now()).rows[0]), "");
    }

    // ---- the full screen (tests/test_fullscreen.py) ------------------------------------------------------------ //

    fn log_of(text: &str) -> ScreenLog {
        let log = ScreenLog::default();
        log.write(text);
        log
    }

    #[test]
    fn the_log_takes_what_is_written_as_a_terminal_would() {
        let log = ScreenLog::default();
        log.write("a");
        log.write("b\nc\n");
        assert_eq!(log.lines(), vec!["ab", "c", ""]);
        assert_eq!(log.view(10), vec!["ab", "c"]); // the empty last line is where the next print goes
        log.write("d");
        assert_eq!(log.view(10), vec!["ab", "c", "d"]);
    }

    #[test]
    fn the_pane_shows_the_newest_lines_that_fit() {
        let log = log_of("1\n2\n3\n4\n5\n");
        assert_eq!(log.view(3), vec!["3", "4", "5"]);
        assert_eq!(log.view(0), Vec::<String>::new());
    }

    #[test]
    fn a_log_line_shows_what_follows_its_last_carriage_return_without_osc_or_marks() {
        let log = log_of("old\rnew \x1b]8;;http://x\x07link\x1b]8;;\x1b\\ \u{2064}text\u{2063}\n");
        assert_eq!(log.view(1), vec!["new link text"]);
    }

    #[test]
    fn the_log_writer_waits_for_the_end_of_a_split_character() {
        let log = Arc::new(ScreenLog::default());
        let mut w = LogWriter::new(log.clone());
        let bytes = "é\n".as_bytes();
        w.write_all(&bytes[..1]).unwrap();
        assert_eq!(log.lines(), vec![""]);
        w.write_all(&bytes[1..]).unwrap();
        assert_eq!(log.lines(), vec!["é", ""]);
        writeln!(w, "\x1b[2mdim\x1b[0m").unwrap();
        assert_eq!(log.view(5), vec!["é", "\x1b[2mdim\x1b[0m"]);
    }

    fn small_frame() -> Frame {
        Frame { rows: (0..4).map(|i| format!("f{i}")).collect(), cursor: (2, 3) }
    }

    #[test]
    fn the_screen_has_the_log_above_the_frame_from_the_top_until_the_pane_is_full() {
        let short = compose(&log_of("one\ntwo\n"), &small_frame(), 8);
        assert_eq!(short.rows, vec!["one", "two", "", "", "f0", "f1", "f2", "f3"]);
        assert_eq!(short.cursor, (6, 3));
        let long = compose(&log_of("1\n2\n3\n4\n5\n6\n"), &small_frame(), 8);
        assert_eq!(long.rows[..4], ["3", "4", "5", "6"]);
        // a frame taller than the screen keeps its end, and the cursor stays on its row
        let tall = compose(&log_of("1\n"), &small_frame(), 3);
        assert_eq!(tall.rows, vec!["f1", "f2", "f3"]);
        assert_eq!(tall.cursor, (1, 3));
    }

    #[test]
    fn rows_are_cut_at_the_edge_keeping_their_colours_and_nothing_else_of_the_terminal() {
        assert_eq!(clip("abcdef", 4), "abcd");
        assert_eq!(clip("\x1b[1mab\x1b[0mcd", 3), "\x1b[1mab\x1b[0mc");
        assert_eq!(clip("a\x1b[2Jb\x1b]0;title\x07c\x07d", 10), "abcd");
        assert_eq!(clip("日本語", 5), "日本"); // a wide character that does not fit whole is left out
        assert_eq!(clip("a\tb", 10), "a       b");
    }

    #[test]
    fn leaving_writes_the_log_with_its_colours_closed_and_a_blank_line_after_it() {
        let lines: Vec<String> = ["\x1b[1m › hi\x1b[0m", "x\rreply \u{2064}text", ""].map(String::from).to_vec();
        assert_eq!(scrollback(&lines, 5000), "\x1b[1m › hi\x1b[0m\x1b[0m\nreply text\x1b[0m\n\x1b[0m\n");
        assert_eq!(scrollback(&lines, 1), "\x1b[0m\n");
    }

    #[test]
    fn a_panic_on_the_full_screen_is_kept_with_where_it_happened_not_written_over_the_screen() {
        keep_panics();
        ON_SCREEN.store(true, Ordering::SeqCst);
        let panicked = std::thread::Builder::new().name("kept".into()).spawn(|| panic!("marker 51c0")).unwrap().join();
        ON_SCREEN.store(false, Ordering::SeqCst);
        assert!(panicked.is_err());
        let kept = take_panics();
        let here = |m: &String| m.starts_with("thread 'kept' panicked at src/tui.rs:") && m.ends_with("marker 51c0");
        assert!(kept.iter().any(here), "{kept:?}");
    }

    #[test]
    fn the_suspend_keys_come_back_also_when_the_command_panics() {
        // a `[command` on the full screen turns Ctrl-Z off; a bug while it runs must not leave the key off in the
        // shell afterwards, which the full screen's guard cannot help: raw mode is already off by then
        let pair = nix::pty::openpty(None, None).unwrap();
        let suspend = || nix::sys::termios::tcgetattr(&pair.slave).unwrap().control_chars[libc::VSUSP];
        let before = suspend();
        assert_ne!(before, SUSPEND.1);
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _keys = disable_suspend(&pair.slave);
            assert_eq!(suspend(), SUSPEND.1, "the key is off while the command runs");
            panic!("a bug while the command runs");
        }));
        assert!(ran.is_err());
        assert_eq!(suspend(), before, "the key is back");
    }
}

#[cfg(test)]
mod file_tests {
    use super::*;

    #[test]
    fn completing_a_directory_keeps_the_menu_open_and_a_file_finishes_only_its_word() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("src")).unwrap();
        std::fs::write(d.path().join("src/main.rs"), "").unwrap();
        let mut i = Input::new(vec![]).with_files(d.path());
        let now = Instant::now();
        i.put("look at @sr");
        assert_eq!(i.paths[0], ("src/".into(), "folder".into()));
        assert_eq!(i.handle(Key::Enter, now), Outcome::Edit);
        assert_eq!(i.text, "look at @src/");
        assert!(i.menu_visible());
        i.handle(Key::Char('m'), now);
        i.handle(Key::Tab, now);
        assert_eq!(i.text, "look at @src/main.rs ");
        assert!(!i.menu_visible());
        i.put("read @mai after");
        for _ in 0..6 {
            i.handle(Key::Left, now);
        }
        i.handle(Key::Enter, now);
        assert_eq!(i.text, "read @src/main.rs  after");
        assert_eq!(i.at, "read @src/main.rs ".len());
    }
}

#[cfg(test)]
mod attachment_tests {
    use super::*;
    #[test]
    fn partial_edits_do_not_break_tokens_or_unicode_space_boundaries() {
        let now = Instant::now();
        let mut i = Input::new(vec![]);
        for key in [Key::Backspace, Key::Delete, Key::WordBack] {
            i.put("a [Image #1] b");
            i.at = 7;
            i.handle(key, now);
            assert_eq!((&*i.text, i.at), ("a  b", 2));
        }
        i.put("字 [Pasted text #2 +23 lines] word");
        i.at = 10;
        i.handle(Key::Char('!'), now);
        assert_eq!(i.text, "字 [Pasted text #2 +23 lines]! word");
        i.put("字\u{202f}word");
        i.handle(Key::WordBack, now);
        assert_eq!(i.text, "字\u{202f}");
        i.put("a\\");
        assert_eq!(i.handle(Key::Enter, now), Outcome::Edit);
        assert_eq!(i.text, "a\n");
    }

    #[test]
    fn wrap_rows_and_cursor_lookup_match_wrap_at_every_offset() {
        // Independent char-by-char oracle verbatim from the original wrap algorithm.
        fn oracle(text: &str, at: usize, room: usize, first_indent: usize) -> (Vec<String>, (usize, usize)) {
            let mut rows = vec![String::new()];
            let mut col = first_indent;
            let mut cursor = None;
            for (i, c) in text.char_indices() {
                if c == '\n' {
                    if i == at {
                        cursor = Some((rows.len() - 1, col));
                    }
                    rows.push(String::new());
                    col = 0;
                    continue;
                }
                let (shown, w) = cell(c);
                if col > 0 && col + w > room {
                    rows.push(String::new());
                    col = 0;
                }
                if i == at {
                    cursor = Some((rows.len() - 1, col));
                }
                rows.last_mut().unwrap().push(shown);
                col += w;
            }
            if col >= room {
                rows.push(String::new());
                col = 0;
            }
            let end = (rows.len() - 1, col);
            (rows, cursor.unwrap_or(end))
        }
        let samples =
            ["", "hello", "0123456789abcdef", "line1\n\nline3 with 界世界 emoji 😀 end", "界界界界界", "abc\ndef\n"];
        for text in samples {
            for room in [4, 7, 12] {
                for indent in [0, 2] {
                    let (rows, starts, last_col) = wrap_rows(text, room, indent);
                    for at in text.char_indices().map(|(i, _)| i).chain(std::iter::once(text.len())) {
                        let (ref_rows, ref_cursor) = oracle(text, at, room, indent);
                        assert_eq!(rows, ref_rows, "rows mismatch text={text:?} room={room} indent={indent}");
                        let got = cursor_in_wrapped(text, &starts, last_col, at, indent);
                        assert_eq!(
                            got, ref_cursor,
                            "cursor mismatch text={text:?} at={at} room={room} indent={indent}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn vim_undo_and_middle_edit_never_return_stale_wrap_cache() {
        let now = Instant::now();
        let footer = Footer { model: "m".into(), level: None, tail: String::new() };
        let mut i = Input::new(vec![]);
        i.set_vim(true);
        let original = format!("{}ALPHA{}", "a".repeat(30), "b".repeat(30));
        i.put(&original);
        let _ = input_frame(&i, 80, &footer, now);
        // Move into the middle of the long draft, replace 'A' with 'Z' (same length & ends), redraw, then undo/redo.
        i.at = 31;
        i.handle(Key::Esc, now);
        i.handle(Key::Char('s'), now);
        i.handle(Key::Char('Z'), now);
        i.handle(Key::Esc, now);
        assert_eq!(i.text.len(), original.len());
        let edited = input_frame(&i, 80, &footer, now);
        assert!(edited.rows.iter().any(|r| r.contains("ZLPHA")), "edited frame: {:?}", edited.rows);
        assert!(!edited.rows.iter().any(|r| r.contains("ALPHA")), "stale cache after edit: {:?}", edited.rows);
        i.handle(Key::Char('u'), now);
        let undone = input_frame(&i, 80, &footer, now);
        assert!(undone.rows.iter().any(|r| r.contains("ALPHA")), "stale cache after vim undo: {:?}", undone.rows);
        assert!(!undone.rows.iter().any(|r| r.contains("ZLPHA")), "stale cache after vim undo: {:?}", undone.rows);
        i.handle(Key::Char('U'), now);
        let redone = input_frame(&i, 80, &footer, now);
        assert!(redone.rows.iter().any(|r| r.contains("ZLPHA")), "stale cache after vim redo: {:?}", redone.rows);
    }
}
