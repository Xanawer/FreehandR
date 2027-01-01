//! What a person sees of a running agent: a plain terminal renderer (stdout or stderr) and the `-p --json` events.
//!
//! The terminal log retains layouts for resizing, search, copying, command folding and retries. Pipes get a
//! single pass over the same events.

mod commands;
mod diff;
mod replay;
pub(crate) use replay::replayed;
mod status;
mod thinking;
mod usage;
pub use usage::ContextUse;

use crate::markdown;
use crate::pyjson;
use crate::questions;
use crate::rich::{self, seg, under, Line, Seg};
use crate::runtime::agent::Agent;
use serde_json::{json, Map, Value};
use std::io::{IsTerminal, Write};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// The schema of the events `-p --json` prints; raised when an event changes its meaning or loses a field.
pub const JSON_SCHEMA: i64 = 1;
const OUTPUT_LINES: usize = 6;

pub use crate::util::clean;

pub fn kfmt(n: f64) -> String {
    if n >= 1e6 {
        format!("{:.1}M", n / 1e6)
    } else if n >= 1e3 {
        format!("{:.1}K", n / 1e3)
    } else {
        format!("{}", n as i64)
    }
}

/// What a context edit did, in tokens: "48.2K → ≈9.6K tokens (-80%)"; in items when no request has reported usage.
pub fn edit_note(data: &Value) -> String {
    let t0 = data.get("tokens_before").and_then(Value::as_i64).unwrap_or(0);
    let t1 = data.get("tokens_after_est").and_then(Value::as_i64);
    let mut note = match t1 {
        Some(t1) if t0 != 0 => {
            let pct = 100.0 * (t1 - t0) as f64 / t0 as f64;
            format!(
                "{} → ≈{} tokens ({}{:.0}%)",
                kfmt(t0 as f64),
                kfmt(t1 as f64),
                if pct >= 0.0 { "+" } else { "" },
                pct
            )
        }
        _ => format!(
            "{} → {} items",
            data.get("before").map(py).unwrap_or_default(),
            data.get("after").map(py).unwrap_or_default()
        ),
    };
    let images = data.get("images_after").and_then(Value::as_i64).unwrap_or(0)
        - data.get("images_before").and_then(Value::as_i64).unwrap_or(0);
    if images != 0 {
        note += &format!(
            " · {}{images} image{}",
            if images > 0 { "+" } else { "" },
            if images.abs() != 1 { "s" } else { "" }
        );
    }
    note
}

fn py(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// What a compaction did, in tokens; it says so when it was the fallback for a context that no longer fit.
pub fn compaction_note(data: &Value) -> String {
    if let Some(why) = data.get("error").filter(|e| crate::util::truthy(Some(e))) {
        return format!("Context compaction skipped: {}", py(why));
    }
    let tokens = |k: &str| crate::util::commas(data.get(k).and_then(Value::as_u64).unwrap_or_default());
    let head = if crate::util::truthy(data.get("fallback")) {
        "Context nearly full, compacted as a fallback"
    } else {
        "Context compacted"
    };
    format!(
        "{head}: {} → ~{} tokens; original transcript archived",
        tokens("tokens_before"),
        tokens("estimated_tokens_after")
    )
}

/// The images a model put into its context to view them: "2 images · 1400×954, 1400×954".
pub fn viewed_note(viewed: &[Value]) -> String {
    let sizes: Vec<String> = viewed
        .iter()
        .map(|v| match v.get("w").filter(|w| crate::util::truthy(Some(w))) {
            Some(w) => format!("{}×{}", py(w), v.get("h").map(py).unwrap_or_default()),
            None => format!("{} KB", v.get("kb").map(py).unwrap_or_else(|| "0".into())),
        })
        .collect();
    let mut shown = sizes.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    if sizes.len() > 3 {
        shown += &format!(", +{}", sizes.len() - 3);
    }
    format!("{} image{} · {shown}", viewed.len(), if viewed.len() != 1 { "s" } else { "" })
}

pub fn cost_text(agent: &Agent, long: bool) -> String {
    cost_of(&agent.meta, long)
}

/// What a session cost, from its meta: "$0.40", on a ChatGPT plan "≈$0.40" (with " at API prices" when *long*),
/// and nothing when the price is unknown or no call has been made.
pub(crate) fn cost_of(m: &Map<String, Value>, long: bool) -> String {
    let known = m.get("cost_known").map(|v| crate::util::truthy(Some(v))).unwrap_or(true);
    if !known || m.get("input_tokens").and_then(Value::as_i64).unwrap_or(0) == 0 {
        return String::new();
    }
    let cost = m.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
    if m.get("auth").and_then(Value::as_str) == Some("chatgpt") {
        return format!("≈${cost:.2}{}", if long { " at API prices" } else { "" });
    }
    format!("${cost:.2}")
}

/// "gpt-6.1-sol · high · context 12.3K/500.0K (2%) · session in 40.1K (80% cached) out 2.0K · $0.05".
pub fn status_text(agent: &Agent) -> String {
    let m = &agent.meta;
    let i = |k: &str| m.get(k).and_then(Value::as_i64).unwrap_or(0);
    let cached = if i("input_tokens") != 0 {
        format!(" ({:.0}% cached)", 100.0 * i("cached_tokens") as f64 / i("input_tokens") as f64)
    } else {
        String::new()
    };
    let cost = cost_text(agent, true);
    let cost = if cost.is_empty() { cost } else { format!(" · {cost}") };
    let last = i("last_context_tokens") as f64;
    let used = match agent.cfg.get("context_window").and_then(Value::as_i64).filter(|w| *w != 0) {
        Some(w) => format!("{}/{} ({:.0}%)", kfmt(last), kfmt(w as f64), 100.0 * last / w as f64),
        None => kfmt(last),
    };
    format!(
        "{} · {} · context {used} · session in {}{cached} out {}{cost}",
        agent.model(),
        agent.cfg.get("reasoning_effort").map(py).unwrap_or_default(),
        kfmt(i("input_tokens") as f64),
        kfmt(i("output_tokens") as f64)
    )
}

/// The footer under the input, as Python's `ui.footer_parts` and `ui.context_share` give it: the model and its
/// effort ("claude-opus-5-5 · high"), the share of the context window the last request used (None before the
/// first one), and the cost once it reaches a cent. After a context edit the share is the runtime's estimate of the
/// edited context until the next request reports usage (Python's `Session.context_level`).
pub fn footer(agent: &Agent) -> crate::tui::Footer {
    let mut footer = footer_of(&agent.cfg, &agent.meta);
    let window = agent.cfg.get("context_window").and_then(Value::as_f64).filter(|w| *w != 0.0);
    if let (Some(_), Some(w), Some(t1)) = (footer.level, window, agent.context_est) {
        footer.level = Some((t1 as f64 / w).min(1.0));
    }
    footer
}

pub(crate) fn footer_of(cfg: &Map<String, Value>, meta: &Map<String, Value>) -> crate::tui::Footer {
    let get = |k: &str| py(cfg.get(k).unwrap_or(&Value::Null));
    let window = cfg.get("context_window").and_then(Value::as_f64).filter(|w| *w != 0.0);
    let used = meta.get("last_context_tokens").and_then(Value::as_f64).filter(|u| *u != 0.0);
    let spent = meta.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
    crate::tui::Footer {
        model: format!("{} · {}", get("model"), get("reasoning_effort")),
        level: window.zip(used).map(|(w, u)| (u / w).min(1.0)),
        tail: if spent >= 0.01 { cost_of(meta, false) } else { String::new() },
    }
}

/// `freehand -p --json`: one JSON object per line on stdout for what the agent does.
pub struct JsonEvents<W: Write + Send> {
    pub out: W,
}

impl<W: Write + Send> JsonEvents<W> {
    pub fn emit(&mut self, obj: &Value) {
        let _ = writeln!(self.out, "{}", pyjson::to_string(obj, pyjson::UNICODE));
        let _ = self.out.flush();
    }

    pub fn observe(&mut self, kind: &str, data: &Value) {
        let with_type = |t: &str| {
            let mut m = serde_json::Map::new();
            m.insert("type".into(), json!(t));
            if let Value::Object(d) = data {
                m.extend(d.clone());
            }
            Value::Object(m)
        };
        match kind {
            "stream" => {
                let name = match data.get("event").and_then(Value::as_str) {
                    Some("response.output_text.delta") => "text",
                    Some("response.reasoning_summary_text.delta") => "reasoning",
                    _ => return,
                };
                let delta = data.get("data").and_then(|d| d.get("delta")).cloned().unwrap_or(json!(""));
                self.emit(&json!({"type": name, "delta": delta}));
            }
            "model_call" => self.emit(&json!({"type": "model_call", "turn": data.get("turn")})),
            "tool_start" => self.emit(&json!({"type": "tool_start", "name": data["name"], "args": data["args"]})),
            "tool_end" => {
                let result = data
                    .get("result")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| py(&data["result"]));
                self.emit(&json!({"type": "tool_end", "name": data["name"], "result": result}))
            }
            "transcript_edit" => self.emit(&with_type("context_edit")),
            "retry" | "transport_fallback" | "compaction_start" | "compaction" | "compaction_failed" => {
                self.emit(&with_type(kind))
            }
            _ => {}
        }
    }
}

// The thread: a turn hangs off one vertical line; each step is a branch, the turn's receipt closes it.
pub const PIPE: &str = " \u{2502}";
pub const BRANCH: &str = " \u{251c}\u{2500} ";
pub const CLOSE: &str = " \u{2570}\u{2500} ";

/// How many lines of a running command's output show under the activity line (Python's `ui.TAIL_LINES`).
pub const TAIL_LINES: usize = 4;
/// Seconds without a byte back before the activity line says the call waits for the server.
const WAIT_NOTE_S: f64 = 5.0;

/// A time as the Python `tui.duration` gives it: "5s", "1m 05s", "2h 03m".
pub fn duration(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, s % 3600 / 60)
    }
}

/// Whether a style shades the background, which keeps the spaces at the end of a line.
fn shaded(style: &str) -> bool {
    style.split(' ').any(|name| name == "band")
}

/// *body* laid out beside *mark* (before its first line) and *rest* (before the others; spaces by default), as the
/// Python `gutter` does: no spaces at the ends of lines and no blank lines above or below. The body is laid out for
/// the width that is left.
pub fn gutter(width: usize, mark: &[Seg], rest: Option<&[Seg]>, body: impl FnOnce(usize) -> Vec<Line>) -> Vec<Line> {
    let mark_len = rich::line_len(mark);
    let blank = vec![seg(" ".repeat(mark_len), "")];
    let rest = rest.unwrap_or(&blank);
    let mut rows: Vec<Line> = body(width.saturating_sub(mark_len).max(10))
        .into_iter()
        .map(|mut segs| {
            while segs.last().is_some_and(|s| s.text.trim_end().is_empty() && !shaded(&s.style)) {
                segs.pop();
            }
            if let Some(last) = segs.last_mut().filter(|s| !shaded(&s.style)) {
                let len = last.text.trim_end().len();
                last.text.truncate(len);
            }
            segs
        })
        .collect();
    let start = rows.iter().position(|r| !r.is_empty()).unwrap_or(rows.len());
    let mut end = rows.len();
    while end > start && rows[end - 1].is_empty() {
        end -= 1;
    }
    rows.truncate(end);
    rows.into_iter()
        .skip(start)
        .enumerate()
        .map(|(i, segs)| {
            let prefix = if i == 0 { mark } else { rest };
            let mut line = Vec::with_capacity(prefix.len() + segs.len());
            line.extend_from_slice(prefix);
            line.extend(segs);
            line
        })
        .collect()
}

fn leads(mut mark: Line, rest: Option<Line>, marked: bool) -> (Line, Line) {
    let mut rest = rest.unwrap_or_else(|| vec![seg(" ".repeat(rich::line_len(&mark)), "")]);
    if marked {
        mark.push(seg("\u{2064}", ""));
        rest.push(seg("\u{2064}", ""));
    }
    (mark, rest)
}

/// The pen going round in the headless activity line (Python's `tui.SPIN`), for something being waited for.
const FRAMES: [char; 6] = ['◜', '◠', '◝', '◞', '◡', '◟'];

/// How a frame and the words beside it are painted.
type Paint = Arc<dyn Fn(char, &str) -> String + Send + Sync>;

/// The activity line for headless runs on a terminal (Python's `ui.Spinner`): a pen going round, what the model is
/// doing and for how long, redrawn in place every 0.12s on a thread of its own until the next line is printed.
/// Interactively the input area shows what the model does instead.
pub struct Spinner {
    stream: Arc<Mutex<Box<dyn Write + Send>>>,
    paint: Paint,
    /// It draws: the stream is a terminal.
    pub enabled: bool,
    /// What it says while it turns ("thinking", "running", …); None once stopped.
    pub label: Option<String>,
    turning: Option<(mpsc::Sender<()>, std::thread::JoinHandle<()>)>,
}

impl Spinner {
    /// A spinner that draws on *stream* when *enabled*.
    pub fn new(stream: Box<dyn Write + Send>, enabled: bool, paint: Paint) -> Spinner {
        Spinner { stream: Arc::new(Mutex::new(stream)), paint, enabled, label: None, turning: None }
    }

    /// One that never draws.
    pub fn off() -> Spinner {
        Spinner::new(Box::new(std::io::sink()), false, Arc::new(|c, w| format!("{c} {w}")))
    }

    /// Turn, saying *label*, from now on.
    pub fn start(&mut self, label: &str) {
        self.stop();
        self.label = Some(label.to_string());
        if !self.enabled {
            return;
        }
        let (tx, rx) = mpsc::channel::<()>();
        let (stream, paint, label, t0) = (self.stream.clone(), self.paint.clone(), label.to_string(), Instant::now());
        let thread = std::thread::spawn(move || {
            let mut i = 0;
            while let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(Duration::from_millis(120)) {
                let words = format!("{label}… {}", duration(t0.elapsed().as_secs_f64()));
                let mut out = stream.lock().unwrap();
                let _ = write!(out, "\r{}\x1b[K", paint(FRAMES[i % FRAMES.len()], &words));
                let _ = out.flush();
                i += 1;
            }
        });
        self.turning = Some((tx, thread));
    }

    /// Stop turning, and clear the line it was drawn on.
    pub fn stop(&mut self) {
        self.label = None;
        if let Some((tx, thread)) = self.turning.take() {
            drop(tx);
            let _ = thread.join(); // a panic painting a frame ended the thread: the line is cleared all the same
            let mut out = self.stream.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = out.write_all(b"\r\x1b[K");
            let _ = out.flush();
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The headless activity line's paint in the theme's colours, as far as the terminal shows them (Python's
/// `Renderer.paint_spinner`): the pen in the accent, the words dim.
pub fn paint_spinner(p: &'static crate::meter::Palette, system: Option<rich::ColorSystem>) -> Paint {
    Arc::new(move |frame, words| {
        rich::render_fg(&frame.to_string(), p.accent, system) + " " + &rich::render_fg(words, p.dim, system)
    })
}

/// The last `limit` lines a running command has written to *path* (*size* bytes when it was looked at),
/// without the "$ command" line the file starts with and without blank ones; of a line rewritten in place (\r),
/// what it says last. Scans backwards so a 16 KB chunk doesn't allocate hundreds of discarded lines.
fn tail_lines(path: &str, size: u64, args: Option<&Value>, limit: usize) -> std::io::Result<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    if limit == 0 {
        return Ok(vec![]);
    }
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(size.saturating_sub(16384)))?;
    let mut bytes = vec![];
    f.read_to_end(&mut bytes)?;
    let raw = String::from_utf8_lossy(&bytes);
    let mut text: &str = &raw;
    if let Some(args) = args.filter(|_| size <= 16384) {
        let cmd = args.get("command").map(py).unwrap_or_default();
        if let Some(rest) =
            text.strip_prefix("$ ").and_then(|s| s.strip_prefix(&cmd)).and_then(|s| s.strip_prefix('\n'))
        {
            text = rest;
        }
    }
    if text.trim().is_empty() {
        return Ok(vec![]);
    }
    let mut out = Vec::with_capacity(limit);
    for raw_line in text.trim_end_matches(['\n', '\r']).rsplit('\n') {
        let line = raw_line.trim_end_matches('\r');
        let shown = line.rsplit('\r').next().unwrap_or("");
        if !shown.trim().is_empty() {
            out.push(shown.to_owned());
            if out.len() == limit {
                break;
            }
        }
    }
    out.reverse();
    Ok(out)
}

/// What a person sees of a running agent, as the Python Freehand's `ui.Renderer` shows it: each turn hangs off a
/// thread down the left side, and the reply is laid out as Markdown a block at a time.
pub struct Renderer {
    out: Box<dyn Write + Send>,
    color: Option<rich::ColorSystem>,
    /// The full screen keeps a layout for each print. A pipe and the plain terminal render once.
    log: Option<Arc<crate::tui::ScreenLog>>,
    group: Option<commands::Group>,
    attempt: Vec<std::ops::Range<usize>>,
    chars_before_call: usize,
    /// The width to lay text out for; None asks the terminal.
    pub width: Option<usize>,
    /// The interactive session, which leaves reasoning out unless `thinking` is "full".
    pub live: bool,
    /// Show reasoning summaries: "off", "titles" or "full".
    pub thinking: String,
    /// A streamed reply line is in progress.
    open: bool,
    /// The streamed line not yet complete.
    partial: String,
    /// Reply lines waiting for the end of their Markdown block.
    md: Vec<String>,
    /// Inside a ``` code block.
    fence: bool,
    /// The current reply already has its branch.
    in_reply: bool,
    /// Anything on screen yet: items are set apart by a line.
    printed: bool,
    /// Inside a turn: items hang off the thread, and the lines between them are the thread too.
    in_turn: bool,
    /// The last model call streamed reply text.
    streamed: bool,
    summary: String,
    summary_shown: usize,
    // What the model is doing, for the activity line (Python's `Renderer.phase` and the fields after it):
    /// "thinking", "writing" or "tool" ("" before the first call), and since when (Unix seconds).
    phase: &'static str,
    phase_t0: f64,
    /// The reasoning step under way, by its title.
    title: Option<String>,
    /// The tool call under way: its name and arguments.
    tool: Option<(String, Value)>,
    /// First line of the running bash command, cached so 30 fps activity redraws don't clone huge heredocs.
    tool_command_line: String,
    /// Where the running command's output is being written.
    tool_file: Option<String>,
    /// The last lines read from it, and what they were read for: (path, size, fifth of a second).
    tail: (Option<(String, u64, i64)>, Vec<String>),
    /// Why the model call is being tried again, and when (Unix seconds) it will be.
    retrying: Option<String>,
    retry_until: f64,
    /// A byte of this model call has come back.
    heard: bool,
    /// Who is waited for, by its host name.
    pub server: String,
    /// Characters streamed this turn, for the activity line's count of tokens.
    pub stream_chars: usize,
    /// The headless activity line.
    pub spinner: Spinner,
}

impl Renderer {
    pub fn new(out: Box<dyn Write + Send>, color: bool) -> Self {
        Renderer {
            out,
            color: color.then_some(rich::ColorSystem::TrueColor),
            log: None,
            group: None,
            attempt: vec![],
            chars_before_call: 0,
            width: None,
            live: false,
            thinking: "titles".into(),
            open: false,
            partial: String::new(),
            md: vec![],
            fence: false,
            in_reply: false,
            printed: false,
            in_turn: false,
            streamed: false,
            summary: String::new(),
            summary_shown: 0,
            phase: "",
            phase_t0: 0.0,
            title: None,
            tool: None,
            tool_command_line: String::new(),
            tool_file: None,
            tail: (None, vec![]),
            retrying: None,
            retry_until: 0.0,
            heard: false,
            server: "the server".into(),
            stream_chars: 0,
            spinner: Spinner::off(),
        }
    }

    /// What the model is doing right now, for the activity line (Python's `Renderer.doing`): the reasoning step
    /// under way by its title, else writing, running a command, or thinking. A call tried again counts down to its
    /// next attempt and says why; a call nothing has come back for yet says it waits for the server (no model
    /// thinks without a byte).
    pub fn doing(&self, now: f64) -> String {
        if self.tool.as_ref().is_some_and(|(name, _)| name == "bash") {
            return "Running".into();
        }
        if self.tool.as_ref().is_some_and(|(name, args)| name == questions::TOOL && args["wait"] == true) {
            return "Waiting for your answer".into();
        }
        if let Some(why) = &self.retrying {
            let left = (self.retry_until - now).ceil() as i64;
            return if left > 0 { format!("Retrying in {left}s · {why}") } else { format!("Retrying now · {why}") };
        }
        if self.phase == "thinking" && !self.heard && now - self.phase_t0 > WAIT_NOTE_S {
            return format!("Waiting for {} to answer", self.server);
        }
        match self.title.as_deref().filter(|t| !t.is_empty()) {
            Some(title) => title.to_string(),
            None if self.phase == "writing" => "Writing".into(),
            None => "Thinking".into(),
        }
    }

    /// The command running now, how many seconds it has run, and the last lines it has written so far.
    pub fn running(&mut self, now: f64) -> Option<(String, f64, Vec<String>)> {
        let (name, _) = self.tool.as_ref()?;
        if name != "bash" {
            return None;
        }
        let secs = now - self.phase_t0;
        let expanded = self.log.as_ref().is_some_and(|log| log.expanded());
        let tail = if expanded { vec![] } else { self.live_tail(TAIL_LINES, now) };
        Some((self.tool_command_line.clone(), secs, tail))
    }

    /// The last lines the running command has written so far (Python's `Renderer.live_tail`): read from its output
    /// file, at most every 0.2s.
    pub fn live_tail(&mut self, limit: usize, now: f64) -> Vec<String> {
        let Some(path) = self.tool_file.as_deref().filter(|_| limit > 0) else { return vec![] };
        let bucket = (now * 5.0) as i64;
        if let Some(((cached_path, _, cached_bucket), lines)) = self.tail.0.as_ref().map(|k| (k, &self.tail.1)) {
            if cached_path == path && *cached_bucket == bucket {
                return lines[lines.len().saturating_sub(limit)..].to_vec();
            }
        }
        let Ok(size) = std::fs::metadata(path).map(|m| m.len()) else { return vec![] };
        let same_size = self.tail.0.as_ref().is_some_and(|(p, s, _)| p == path && *s == size);
        let key = (path.to_owned(), size, bucket);
        if same_size {
            self.tail.0 = Some(key);
        } else {
            let lines = tail_lines(&key.0, size, self.tool.as_ref().map(|(_, args)| args), limit.max(TAIL_LINES))
                .unwrap_or_default();
            self.tail = (Some(key), lines);
        }
        let lines = &self.tail.1;
        lines[lines.len().saturating_sub(limit)..].to_vec()
    }

    /// A reasoning summary arrives as "**Title**" and a paragraph: while the step is under way its title is the
    /// activity line; a summary without a bold title gets its first line once it is complete (*done*).
    fn find_title(&mut self, done: bool) {
        if self.title.is_some() {
            return;
        }
        let trimmed = self.summary.trim_start();
        if let Some(after_open) = trimmed.strip_prefix("**") {
            if let Some(first_len) = after_open.chars().next().map(char::len_utf8) {
                if let Some(rel) = after_open[first_len..].find("**") {
                    let inner_end = first_len + rel;
                    let after_close = &after_open[inner_end + 2..];
                    let trailing_ws = after_close.len() - after_close.trim_start().len();
                    let lead = self.summary.len() - trimmed.len();
                    self.title = Some(after_open[..inner_end].trim().to_string());
                    self.summary_shown = lead + 2 + inner_end + 2 + trailing_ws;
                    return;
                }
            }
        }
        if done && !trimmed.is_empty() {
            let first = crate::util::splitlines(self.summary.trim()).next().unwrap_or("");
            self.title = Some(first.chars().take(100).collect());
            self.summary_shown = self.summary.find(first).unwrap_or_default() + first.len();
        }
    }

    /// The line the context-edit stage ends on, printed the same way (Python's `Renderer.context_edit` and
    /// `meter.Slam.line`), set apart in the log.
    fn context_edit(&mut self, data: &Value) {
        self.close_line();
        self.gap("edit");
        let between = data.get("when").and_then(Value::as_str) == Some("between turns");
        let label = if between { "You edited the context" } else { "The model edited its own context" };
        let text = vec![seg(" ◆ ", ""), seg(label, "bold"), seg(" · ", "dim"), seg(clean(&edit_note(data)), "")];
        self.block(vec![], None, text, false);
    }

    fn images_viewed(&mut self, viewed: &[Value], data: &Value) {
        self.close_line();
        self.gap("tool");
        let label = clean(&format!("Viewed {}", viewed_note(viewed)));
        let before = data["tokens_before"].as_i64().unwrap_or_default();
        let meta = data["tokens_after_est"].as_i64().filter(|_| before != 0).map(|after| {
            let sign = if after >= before { "+" } else { "-" };
            format!("≈{sign}{} tokens", kfmt(after.abs_diff(before) as f64))
        });
        self.layout(false, move |width, _| {
            let mut row = vec![seg(BRANCH, "rule"), seg("◉ ", "accent"), seg(label.clone(), "")];
            if let Some(meta) = &meta {
                let used = rich::line_len(&row) + 1 + rich::cell_len(meta);
                row.push(seg(" ".repeat(width.min(110).saturating_sub(used).max(2)), ""));
                row.push(seg(meta, "dim"));
            }
            rich::wrap(&row, width)
        });
    }

    fn retry(&mut self, data: &Value, fallback: bool) {
        self.spinner.stop();
        let streamed = self.log.is_none() && (self.open || !self.partial.is_empty() || !self.md.is_empty());
        self.discard_attempt();
        if fallback {
            self.retried(&json!({"reason": data["message"], "detail": data["detail"]}), true);
            if let Some(note) = self.retrying.clone() {
                self.notice(&note, "warn");
            }
        } else {
            self.retried(data, false);
            if !self.live {
                let reason = data.get("reason").map(py).unwrap_or_default();
                let detail = data
                    .get("detail")
                    .filter(|v| crate::util::truthy(Some(v)))
                    .map(|d| format!(": {}", py(d)))
                    .unwrap_or_default();
                let attempt = data["attempt"].as_u64().unwrap_or(1);
                let count = match data.get("max_retries").filter(|m| !m.is_null()) {
                    Some(m) => format!("retry {attempt}/{}", py(m)),
                    None => format!("attempt {}", attempt.saturating_add(1)),
                };
                let wait = data["wait_s"].as_f64().unwrap_or_default();
                self.notice(&format!("⚠ {reason}{detail}; retrying in {wait:.1}s ({count})"), "warn");
            }
        }
        if streamed {
            self.notice("The reply was cut off; it starts again below.", "dim");
        }
        self.spinner.start("thinking");
    }

    /// A model call is tried again (Python's `Renderer.retry`): why, in a few words, and when it will be, for the
    /// activity line. A fallback to another transport has no countdown.
    fn retried(&mut self, data: &Value, fallback: bool) {
        let said = |k: &str| data.get(k).filter(|v| crate::util::truthy(Some(v))).map(py).unwrap_or_default();
        let reason = said("reason");
        let code = data.get("status").filter(|v| crate::util::truthy(Some(v)));
        let mut why = match code {
            Some(code) => format!("HTTP {}", py(code)),
            None if reason.contains("cut") => "connection cut".into(),
            None if reason.contains("refused") => "connection refused".into(),
            None if reason.contains("answer") || reason.contains("reach") => "no answer".into(),
            None if !reason.is_empty() => reason.clone(),
            None => "failed".into(),
        };
        let mut detail = said("detail");
        if reason.contains("refused") && code.is_none() {
            detail = format!("is the server running at {}?", self.server);
        }
        if !detail.is_empty() {
            why = format!("{why}: {detail}");
        }
        if crate::util::truthy(data.get("waiting_for_network")) {
            why = format!("Waiting for network · {why}");
        }
        if !fallback {
            let attempt = data.get("attempt").and_then(Value::as_i64).unwrap_or(1);
            why += &match data.get("max_retries").filter(|m| !m.is_null()) {
                Some(most) => {
                    let layer = data.get("layer").map(py).unwrap_or_else(|| "stream".into());
                    format!(" · {layer} retry {attempt}/{}", py(most))
                }
                None => format!(" · attempt {}", attempt + 1),
            };
            let wait = data.get("wait_s").and_then(Value::as_f64).unwrap_or(0.0);
            let at = data.get("retry_at").and_then(Value::as_f64).filter(|t| *t != 0.0);
            self.retry_until = at.unwrap_or_else(|| crate::util::now() + wait);
        }
        self.title = None;
        self.retrying = Some(why);
    }

    /// The headless renderer, on stderr: on a terminal it also draws the activity line, in the colours of the theme
    /// *theme* (a setting: "dark", "light" or "auto").
    pub fn stderr(theme: Option<&str>) -> Self {
        let tty = std::io::stderr().is_terminal();
        let mut r = Renderer::new(Box::new(std::io::stderr()), tty);
        let env = |k: &str| std::env::var(k).ok();
        crate::theme::select(theme.unwrap_or("auto"));
        let _ = crate::tui::appearance::headless();
        r.color = tty.then(|| rich::color_system(env)).flatten();
        let paint = paint_spinner(crate::theme::current(), r.color);
        r.spinner = Spinner::new(Box::new(std::io::stderr()), tty, paint);
        r
    }

    pub fn screen(log: Arc<crate::tui::ScreenLog>) -> Self {
        let mut r = Self::new(Box::new(crate::tui::LogWriter::new(log.clone())), true);
        r.log = Some(log);
        r.live = true;
        r
    }

    pub fn stdout() -> Self {
        Renderer::new(Box::new(std::io::stdout()), std::io::stdout().is_terminal())
    }

    fn paint(&self, code: &str, text: &str) -> String {
        if self.color.is_some() {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    /// The width text is laid out for: the one set, else as rich finds it (`COLUMNS`, then the terminal), else 80.
    pub fn cols(&self) -> usize {
        self.width
            .or_else(|| std::env::var("COLUMNS").ok().and_then(|c| c.parse().ok()))
            .or_else(|| crossterm::terminal::size().ok().map(|(w, _)| w as usize).filter(|&w| w > 0))
            .unwrap_or(80)
    }

    fn draw_into(line: &[Seg], color: Option<rich::ColorSystem>, out: &mut String) {
        let Some(system) = color else {
            for s in line {
                out.push_str(&s.text);
            }
            return;
        };
        for s in line {
            if s.style.is_empty() {
                out.push_str(&s.text);
                continue;
            }
            let link = s.style.split(' ').find_map(|name| name.strip_prefix("web="));
            if let Some(url) = link {
                crate::tui::ScreenLog::link_start(out, url);
            }
            out.push_str("\x1b[");
            let mark = out.len();
            let mut first = true;
            for name in s.style.split(' ') {
                if let Some(code) = crate::theme::sgr_for(name, system) {
                    if !first {
                        out.push(';');
                    }
                    first = false;
                    out.push_str(code);
                }
            }
            if out.len() == mark {
                out.truncate(mark - 2);
                out.push_str(&s.text);
            } else {
                out.push('m');
                out.push_str(&s.text);
                out.push_str("\x1b[0m");
            }
            if link.is_some() {
                out.push_str("\x1b]8;;\x1b\\");
            }
        }
    }

    pub(super) fn draw_lines(lines: &[Line], color: Option<rich::ColorSystem>) -> String {
        let cap: usize = lines.iter().map(|l| l.iter().map(|s| s.text.len() + 12).sum::<usize>() + 1).sum();
        let mut out = String::with_capacity(cap);
        for l in lines {
            Self::draw_into(l, color, &mut out);
            out.push('\n');
        }
        out
    }

    fn print(&mut self, lines: &[Line]) {
        self.spinner.stop();
        if self.log.is_some() {
            let fixed = lines.to_vec();
            self.layout(false, move |_, _| fixed.clone());
            return;
        }
        let buf = Self::draw_lines(lines, self.color);
        let _ = self.out.write_all(buf.as_bytes());
        let _ = self.out.flush();
    }

    fn layout(&mut self, user: bool, draw: impl Fn(usize, bool) -> Vec<Line> + Send + 'static) {
        if let Some(log) = &self.log {
            log.print(
                user,
                Box::new(move |w, expanded| Self::draw_lines(&draw(w, expanded), Some(rich::ColorSystem::TrueColor))),
            );
        } else {
            self.print(&draw(self.cols(), false));
        }
    }

    fn layout_expandable(&mut self, user: bool, draw: impl Fn(usize, bool) -> Vec<Line> + Send + 'static) {
        if let Some(log) = &self.log {
            log.print_expandable(
                user,
                Box::new(move |w, expanded| Self::draw_lines(&draw(w, expanded), Some(rich::ColorSystem::TrueColor))),
            );
        } else {
            self.print(&draw(self.cols(), false));
        }
    }

    /// The zero-width marks are private to the screen. They never reach a pipe or the scrollback on exit.
    fn block(&mut self, mark: Line, rest: Option<Line>, text: Line, user: bool) {
        let marked = self.log.is_some();
        let (mark, rest) = leads(mark, rest, marked);
        self.layout(user, move |width, _| {
            let rows = gutter(width, &mark, Some(&rest), |w| rich::wrap_for(&text, w, 8, marked));
            if !user {
                return rows;
            }
            rows.into_iter()
                .map(|row| {
                    let room = width.saturating_sub(rich::line_len(&row));
                    let mut line: Line = row.into_iter().map(|s| seg(s.text, under("band", &s.style))).collect();
                    if room > 0 {
                        line.push(seg(" ".repeat(room), "band"));
                    }
                    rich::truncate(line, width)
                })
                .collect()
        });
    }

    /// Something was printed past the renderer (the welcome): the next item is set apart from it.
    pub fn mark_printed(&mut self) {
        self.printed = true;
    }

    pub fn close_line(&mut self) {
        self.spinner.stop();
        if std::mem::take(&mut self.open) {
            let partial = std::mem::take(&mut self.partial);
            if !partial.is_empty() {
                self.emit(&partial);
            }
        }
        self.flush_md();
    }

    fn flush_md(&mut self) {
        if self.md.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.md).join("\n");
        self.fence = false;
        self.reply(&text);
    }

    /// A block of the reply: the first beside a branch off the thread, the later ones under the thread, a line apart.
    pub fn reply(&mut self, text: &str) {
        let before = self.log.as_ref().map(|log| log.mark());
        let rest = vec![seg(format!("{PIPE}  "), "rule")];
        let mark = if self.in_reply {
            self.print(&[vec![seg(PIPE, "rule")]]);
            rest.clone()
        } else {
            self.gap("reply");
            self.in_reply = true;
            vec![seg(BRANCH, "rule")]
        };
        let document = markdown::parse(&clean(text), self.color.is_some());
        let marked = self.log.is_some();
        let (mark, rest) = leads(mark, Some(rest), marked);
        self.layout(false, move |width, _| gutter(width, &mark, Some(&rest), |w| document.render(w, marked)));
        if let (Some(log), Some(first)) = (&self.log, before) {
            self.attempt.push(first..log.mark());
        }
    }

    /// A retry streams the reply from its beginning, including any complete paragraphs already laid out.
    fn discard_attempt(&mut self) {
        if let Some(log) = &self.log {
            log.discard(&mut self.attempt);
        }
        self.stream_chars = self.chars_before_call;
        self.in_reply = false;
        self.streamed = false;
        self.open = false;
        self.fence = false;
        self.partial.clear();
        self.md.clear();
        self.summary.clear();
        self.summary_shown = 0;
        self.title = None;
    }

    /// Streamed reply text is taken a line at a time, as each line completes.
    fn write(&mut self, text: &str) {
        self.spinner.stop();
        self.open = true;
        let Some(first_nl) = text.find('\n') else {
            self.partial.push_str(text);
            return;
        };
        let mut rest = if self.partial.is_empty() {
            text
        } else {
            let mut first = std::mem::take(&mut self.partial);
            first.push_str(&text[..first_nl]);
            self.emit(&first);
            &text[first_nl + 1..]
        };
        while let Some(i) = rest.find('\n') {
            self.emit(&rest[..i]);
            rest = &rest[i + 1..];
        }
        if !rest.is_empty() {
            self.partial.push_str(rest);
        }
    }

    /// Reply lines are laid out as Markdown a block at a time: at a blank line, or when a code fence closes.
    fn emit(&mut self, line: &str) {
        let stripped = line.trim();
        if stripped.starts_with("```") || stripped.starts_with("~~~") {
            self.md.push(line.to_string());
            self.fence = !self.fence;
            if !self.fence {
                self.flush_md();
            }
        } else if self.fence {
            self.md.push(line.to_string());
        } else if stripped.is_empty() {
            self.flush_md();
        } else {
            self.md.push(line.to_string());
        }
    }

    /// A new item: the line between it and the last one, which inside a turn is the thread.
    fn gap(&mut self, kind: &str) {
        // An aside printed while bash runs must leave its mutable line in place for the result.
        if !self.group.as_ref().is_some_and(commands::Group::running) {
            self.end_group();
        }
        if kind != "reply" {
            self.in_reply = false;
        }
        if self.printed {
            let line = if self.in_turn { vec![seg(PIPE, "rule")] } else { vec![] };
            self.print(&[line]);
        }
        self.printed = true;
    }

    /// Let the terminal wrap the status naturally, even when the session path is wider than the screen.
    pub fn headless_status(&mut self, text: &str) {
        self.settle();
        self.close_line();
        self.gap("done");
        self.print(&[vec![seg(clean(text), "dim")]]);
    }

    /// End the thread with its closing branch: the turn's receipt, or what went wrong.
    pub fn close_turn(&mut self, text: Line) {
        self.close_line();
        self.gap("done");
        self.block(vec![seg(CLOSE, "rule")], None, text, false);
        self.in_turn = false;
    }

    /// What a line under the thread starts with: the thread while a turn is open, the same room without one.
    fn lead(&self) -> Line {
        if self.in_turn {
            vec![seg(format!("{PIPE}  "), "rule")]
        } else {
            vec![seg("  ", "")]
        }
    }

    /// The person's own command and output. An open turn keeps its thread beside this aside.
    pub fn shell(&mut self, command: &str, rc: i32, output: &str) {
        self.close_line();
        self.gap("shell");
        let head = vec![seg(format!(" ! {}", clean(command)), "shell.bold")];
        let marked = self.log.is_some();
        self.layout(false, move |width, _| rich::wrap_for(&head, width, 8, marked));
        let indent = if self.in_turn { " │    " } else { "      " };
        let keep = if self.live {
            (crossterm::terminal::size().unwrap_or((80, 24)).1 as usize).saturating_sub(12).max(20)
        } else {
            40
        };
        self.output_lines(output, (rc != 0).then(|| format!("exit {rc}")), indent, keep);
    }

    fn output_lines(&mut self, output: &str, status: Option<String>, indent: &'static str, keep: usize) {
        let lines: Vec<_> = crate::util::splitlines(output.trim_end_matches('\n')).map(clean).collect();
        let live = self.live;
        let marked = self.log.is_some();
        self.layout_expandable(false, move |width, expanded| {
            let mut rows = Vec::new();
            let mut add = |text: &str, style: &str| {
                let prefix = if marked { format!("{indent}\u{2064}") } else { indent.to_string() };
                rows.push(vec![
                    seg(prefix, "rule"),
                    seg(crate::tui::fit(text, width.saturating_sub(7).max(20)), style),
                ]);
            };
            if lines.is_empty() {
                add("(no output)", "dim");
            }
            for (i, line) in lines.iter().enumerate() {
                if !expanded && lines.len() > keep && i >= keep / 2 && i < lines.len() - (keep - keep / 2 - 1) {
                    if i == keep / 2 {
                        let extra = if live { " (ctrl+o for all of it)" } else { "" };
                        add(&format!("… +{} lines{extra}", lines.len() - keep + 1), "dim");
                    }
                    continue;
                }
                add(line, "dim");
            }
            if let Some(status) = &status {
                add(status, "err");
            }
            rows
        });
    }

    /// A slash command as it was typed. Not on a band and not the start of a turn: it is a word to Freehand, not to
    /// the model, and its answer follows right under it.
    pub fn command(&mut self, text: &str) {
        self.close_line();
        self.gap("command");
        let text = vec![seg(clean(text), "")];
        self.block(vec![seg(" \u{203a} ", "accent.bold")], None, text, false);
    }

    /// A note set apart from what came before, under the thread while a turn is open.
    pub fn notice(&mut self, text: &str, style: &str) {
        self.close_line();
        self.gap("notice");
        let lead = self.lead();
        let text = vec![seg(clean(text), style)];
        self.block(lead.clone(), Some(lead), text, false);
    }

    /// The model's questions in the thread, each with the person's answer under it. Questions left for later stay as
    /// asked: the answer arrives as a message of its own.
    fn exchange(&mut self, args: &Value, result: &str) {
        let data: Value = serde_json::from_str(result).unwrap_or_default();
        let status = data["status"].as_str().unwrap_or("");
        if !matches!(status, "answered" | "skipped" | "pending") {
            let known = matches!(status, "already_pending" | "not_pending");
            return self.notice(&questions::receipt(result).1, if known { "dim" } else { "err" });
        }
        let one = |v: &Value, k: &str| clean(v[k].as_str().unwrap_or(""));
        let mut pairs: Vec<(String, Option<String>)> =
            questions::answered(result).iter().map(|a| (one(a, "question"), Some(one(a, "answer")))).collect();
        if pairs.is_empty() {
            pairs = args["questions"].as_array().into_iter().flatten().map(|q| (one(q, "title"), None)).collect();
        }
        let n = pairs.len();
        let mut body = vec![seg(if n == 1 { "Asked 1 question".into() } else { format!("Asked {n} questions") }, "")];
        for (question, answer) in pairs {
            body.push(seg(format!("\n{question}"), "dim"));
            body.extend(answer.map(|a| seg(format!("\n\u{203a} {a}"), "")));
        }
        if status == "skipped" {
            body.push(seg("\nSkipped", "dim"));
        }
        self.close_line();
        self.gap("tool");
        let first = if self.in_turn { vec![seg(BRANCH, "rule")] } else { self.lead() };
        let rest = self.lead();
        self.block(first, Some(rest), body, false);
    }

    /// A message the person sent, on a shaded band across the full width; it opens the turn.
    pub fn user(&mut self, text: &str, attachments: &[String]) {
        // Answers to the model's questions read as what was said, not as the form that was sent.
        let text = questions::said(text);
        self.close_line();
        self.gap("user");
        let lines: Vec<String> = crate::util::splitlines(text).map(clean).collect();
        let mut shown = if lines.is_empty() { vec![String::new()] } else { lines };
        if shown.len() > 12 {
            // the end stays in sight: a question asked after a long paste is there
            let n = shown.len();
            let tail = shown.split_off(n - 3);
            shown.truncate(6);
            shown.push(format!("\u{2026} {} more lines", n - 9));
            shown.extend(tail);
        }
        let mut body = vec![seg(shown.join("\n"), "bold")];
        for label in attachments {
            body.push(seg(format!("\n\u{23bf}  {label}"), "bold dim"));
        }
        self.block(vec![seg(" \u{203a} ", "accent.bold")], None, body, true);
        self.in_turn = true;
    }

    /// A turn starts (Python's `Session.start_turn` zeroes the count of what it streams): a command the last one
    /// left without its end (a turn that broke off) is not running in this one.
    pub fn start_turn(&mut self) {
        self.stream_chars = 0;
        self.forget_command();
    }

    pub(super) fn end_group(&mut self) {
        if let Some(mut group) = self.group.take() {
            if let Some(log) = self.log.as_deref() {
                group.attach(log);
            } else {
                self.print(&group.plain(self.cols()));
            }
        }
    }

    /// The command under way is over without a `tool_end`: a stop cancels it, and the agent leaves the call there.
    /// Python's `Renderer.interrupted` keeps it, so its activity line says "Running" through the next turn.
    fn forget_command(&mut self) {
        if let Some(g) = &self.group {
            g.end(self.log.as_deref(), None);
        }
        self.end_group();
        if self.tool.take().is_some() {
            (self.tool_file, self.tail) = (None, (None, vec![]));
            (self.phase, self.phase_t0) = ("thinking", crate::util::now());
        }
    }

    /// The person stopped the turn.
    pub fn interrupted(&mut self) {
        self.forget_command();
        self.reasoning_done(false);
        self.close_turn(vec![seg("Interrupted", "err"), seg(" \u{b7} tell the model what to do instead", "dim")]);
    }

    /// The end of a turn in the interactive session, as the Python `Interactive.send` closes it: the receipt, or
    /// what went wrong.
    pub fn end_turn(&mut self, status: &str, summary: &str, elapsed: f64) {
        self.settle();
        self.close_line();
        let text = match status {
            "context_full" => vec![seg(
                format!(
                    "The conversation no longer fits: {summary}. /context opens the transcript so you can cut it \
                     down (the model's own edits work the same way), /new starts a fresh session, /model can \
                     switch to a model with a larger window."
                ),
                "err",
            )],
            "replied" | "done" => vec![seg("\u{2713} ", "ok"), seg(format!("Worked for {}", duration(elapsed)), "dim")],
            _ => vec![seg(format!("{status}: {summary}"), "err")],
        };
        self.close_turn(text);
    }

    /// A reasoning step has ended; the interactive session leaves it out unless /thinking full is set.
    fn settle(&mut self) {
        self.reasoning_done(true);
    }

    pub(crate) fn stop_headless(&mut self) {
        self.reasoning_done(false);
        self.close_line();
    }

    pub fn line(&mut self, code: &str, text: &str) {
        self.close_line(); // which stops the spinner
                           // an item of its own: a reply after it starts a new branch, set apart
        self.in_reply = false;
        self.printed = true;
        let t = self.paint(code, &clean(text));
        let _ = writeln!(self.out, "{t}");
        let _ = self.out.flush();
    }

    /// Lines laid out elsewhere (the welcome), written as they are.
    pub fn raw(&mut self, text: &str) {
        self.spinner.stop();
        let _ = writeln!(self.out, "{text}");
        let _ = self.out.flush();
    }

    /// A command's answer, indented under the command, beside the thread while a turn is under way (Python's
    /// `Renderer.info`).
    pub fn info(&mut self, text: &str, style: &str) {
        self.info_parts(vec![seg(text, style)]);
    }

    pub(crate) fn info_parts(&mut self, mut text: Line) {
        self.close_line();
        self.in_reply = false;
        self.printed = true;
        let lead = self.lead();
        for part in &mut text {
            part.text = clean(&part.text);
        }
        self.block(lead.clone(), Some(lead), text, false);
    }

    pub fn dim(&mut self, text: &str) {
        self.line("2", text);
    }

    pub fn warn(&mut self, text: &str) {
        self.line("33", text);
    }

    pub fn error(&mut self, text: &str) {
        self.line("31", text);
    }

    fn reasoning_done(&mut self, finished: bool) {
        self.find_title(true);
        let summary = std::mem::take(&mut self.summary);
        let shown = std::mem::take(&mut self.summary_shown);
        let Some(title) = self.title.take() else { return };
        if self.thinking == "off" || (self.live && self.thinking != "full") {
            return;
        }
        self.close_line();
        self.gap("reasoning");
        let title = clean(&if finished { thinking::past_tense(&title) } else { title });
        self.layout(false, move |width, _| rich::wrap(&[seg(format!(" ◇ {title}"), "")], width));
        if self.thinking == "full" {
            for line in crate::util::splitlines(summary[shown..].trim()).filter(|line| !line.trim().is_empty()) {
                let mark = vec![seg(format!("{PIPE} "), "rule")];
                self.block(mark.clone(), Some(mark), vec![seg(clean(line), "dim italic")], false);
            }
        }
        self.spinner.start("thinking");
    }

    /// The turn ended with this reply: printed here when the service sent it whole instead of as text deltas.
    pub fn finish_reply(&mut self, text: &str) {
        if !self.streamed && !text.trim().is_empty() {
            self.close_line();
            self.reply(text.trim_end());
        }
    }

    pub fn observe(&mut self, kind: &str, data: &Value) {
        match kind {
            "model_call" => {
                self.settle();
                self.attempt.clear();
                self.chars_before_call = self.stream_chars;
                self.in_reply = false;
                self.streamed = false;
                (self.retrying, self.heard) = (None, false);
                (self.phase, self.phase_t0) = ("thinking", crate::util::now());
                self.spinner.start("thinking");
            }
            "stream" => {
                (self.retrying, self.heard) = (None, true);
                let delta = data.get("data").and_then(|d| d.get("delta")).and_then(Value::as_str).unwrap_or("");
                match data.get("event").and_then(Value::as_str).unwrap_or("") {
                    "response.output_text.delta" => {
                        self.settle();
                        self.stream_chars += delta.chars().count();
                        self.phase = "writing";
                        self.streamed = self.streamed || !delta.is_empty();
                        self.write(delta);
                    }
                    "response.reasoning_summary_part.added" => self.settle(),
                    "response.reasoning_summary_text.delta" => {
                        self.stream_chars += delta.chars().count();
                        self.summary.push_str(delta);
                        self.find_title(false);
                    }
                    "response.reasoning_summary_part.done" => self.find_title(true),
                    event @ ("response.output_item.done" | "response.completed") => {
                        self.settle();
                        if self.open {
                            self.close_line();
                            if event != "response.completed" {
                                self.spinner.start("thinking");
                            }
                        }
                    }
                    _ => {}
                }
            }
            "tool_start" => {
                self.settle();
                self.close_line();
                self.tool_file = data.get("output").and_then(Value::as_str).map(String::from);
                self.tail = (None, vec![]);
                self.tool = Some((data.get("name").map(py).unwrap_or_default(), data["args"].clone()));
                self.tool_command_line = if data["name"] == "bash" {
                    let cmd = data["args"].get("command").map(py).unwrap_or_default();
                    crate::util::splitlines(cmd.trim()).next().unwrap_or_default().to_owned()
                } else {
                    String::new()
                };
                (self.phase, self.phase_t0) = ("tool", crate::util::now());
                if data["name"] == questions::TOOL {
                    self.end_group();
                    return;
                }
                let args = &data["args"];
                if self.live && data["name"] == "bash" {
                    if self.group.is_none() {
                        self.gap("tool");
                    }
                    self.group.get_or_insert_with(Default::default).add(
                        self.log.as_deref(),
                        args,
                        self.tool_file.clone(),
                    );
                    return;
                }
                if !self.live {
                    self.gap("tool");
                    let name = data["name"].as_str().unwrap_or("");
                    self.print(&[commands::headless(name, args, self.cols())]);
                    if name == "bash" {
                        self.spinner.start("running");
                    }
                }
            }
            "tool_end" => {
                self.spinner.stop();
                (self.tool, self.tool_file, self.heard) = (None, None, true);
                self.tool_command_line.clear();
                (self.phase, self.phase_t0) = ("thinking", crate::util::now());
                let result = data.get("result").and_then(Value::as_str).unwrap_or("");
                if data["name"] == questions::TOOL {
                    self.exchange(&data["args"], result);
                } else if data["name"] == "bash" {
                    if let Some(group) = &self.group {
                        group.end(self.log.as_deref(), Some(result));
                    } else {
                        let (body, ok, status) = commands::parts(result);
                        self.output_lines(body, (!ok).then_some(status), " │    ", OUTPUT_LINES);
                    }
                } else {
                    let width = self.cols().saturating_sub(7).max(20);
                    let rows: Vec<_> = crate::util::splitlines(result)
                        .take(3)
                        .map(|s| vec![seg(" │    ", "rule"), seg(crate::tui::fit(&clean(s), width), "err")])
                        .collect();
                    self.print(&rows);
                }
            }
            "retry" | "transport_fallback" => self.retry(data, kind == "transport_fallback"),
            "transcript_edit" => {
                if let Some(v) = data.get("viewed").and_then(Value::as_array).filter(|v| !v.is_empty()) {
                    self.images_viewed(v, data);
                } else {
                    self.context_edit(data);
                }
            }
            "compaction_start" => self.spinner.start("compacting context"),
            "compaction" | "compaction_failed" => {
                let style = if crate::util::truthy(data.get("error")) { "warn" } else { "dim" };
                self.notice(&compaction_note(data), style);
                self.spinner.start("thinking");
            }
            "delivered" => self.user(data.get("text").and_then(Value::as_str).unwrap_or(""), &[]),
            _ => {}
        }
    }
}

/// The line left in the terminal when an interactive session ends: what it used, and how to come back to it
/// (Python's `Interactive.goodbye`).
pub fn goodbye_text(meta: &Map<String, Value>, session: &str) -> String {
    let n = |k: &str| meta.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    let mut parts = vec!["Session saved".to_string()];
    if n("input_tokens") != 0.0 {
        parts.push(format!("{} in · {} out", kfmt(n("input_tokens")), kfmt(n("output_tokens"))));
    }
    let cost = cost_of(meta, false);
    if !cost.is_empty() {
        parts.push(cost);
    }
    parts.push(format!("freehand -c resumes it here (or --resume {session})"));
    parts.join(" · ")
}

/// The key a session signs with, named as /status lists the credentials: "NAME saved" or "NAME in the
/// environment" ("" for none).
pub fn key_text(env: &str) -> String {
    if env.is_empty() {
        String::new()
    } else if std::env::var(env).is_ok_and(|v| !v.is_empty()) {
        format!("{env} in the environment")
    } else if crate::runtime::providers::api_key(env).is_some() {
        format!("{env} saved")
    } else {
        String::new()
    }
}

/// The `host:port` of an address as Python's `urlparse(...).netloc` reads it, or "the server" when it has none.
pub fn netloc(api_base: &str) -> String {
    let scheme = api_base.find("://").filter(|&i| {
        let s = &api_base[..i];
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    });
    let rest = scheme.map_or(api_base, |i| &api_base[i + 1..]);
    let host = rest.strip_prefix("//").map(|r| &r[..r.find(['/', '?', '#']).unwrap_or(r.len())]).unwrap_or("");
    if host.is_empty() {
        "the server".into()
    } else {
        host.to_string()
    }
}

/// How this session signs its requests: which credential, and the service when it is not the provider's own
/// (a gateway). Its words match /status's list of credentials, so the two never seem to disagree.
pub fn plan_text(agent: &Agent) -> String {
    plan_of(&agent.cfg, &agent.meta)
}

pub(crate) fn plan_of(config: &Map<String, Value>, meta: &Map<String, Value>) -> String {
    use crate::runtime::{auth::method::Method, providers};
    let cfg = |k: &str| config.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let provider = Some(cfg("provider")).filter(|p| !p.is_empty()).unwrap_or_else(|| providers::RESPONSES.into());
    let env = cfg("api_key_env");
    let base = cfg("api_base").trim_end_matches('/').to_string();
    let own = providers::get(Some(&provider)).map(|p| p.api_base().trim_end_matches('/').to_string());
    let own = own.unwrap_or_default();
    let via = if !base.is_empty() && !own.is_empty() && base != own {
        format!(" via {}", netloc(&base))
    } else {
        String::new()
    };
    if crate::runtime::cliproxy::active(config) {
        let source = crate::runtime::cliproxy::credential().map(|(_, source)| source).unwrap_or("missing key");
        return format!("CLIProxy · {}{via} · {source}", providers::format_name(&provider));
    }
    if let Ok(Some(p)) = crate::runtime::auth::oauth::OAuth::selected(config) {
        return format!("Using {}", p.label());
    }
    let method = Method::of(config).unwrap_or(Method::None);
    let signed =
        if method == Method::Google { Some("Google Cloud sign-in".to_string()) } else { method.external_label(config) };
    if let Some(signed) = signed {
        let at = if base.is_empty() { &own } else { &base };
        let name = crate::services::service_of(&provider, at).map_or_else(|| netloc(at), |s| s.label.to_string());
        return format!("{name} · {signed}");
    }
    let key = key_text(&env);
    // At another service the provider's default key is never used. Name the option that actually works there.
    let unnamed = !via.is_empty() && env.is_empty();
    if provider == providers::ANTHROPIC {
        return if unnamed {
            format!("Anthropic API · no API key{via}: --api-key-env names one")
        } else if key.is_empty() {
            "Anthropic API · no key: freehand login anthropic".into()
        } else {
            format!("Anthropic API{via} · {key}")
        };
    }
    if provider == providers::COPILOT {
        return "Using GitHub Copilot subscription (official SDK)".into();
    }
    if provider == providers::CHAT {
        let base = Some(cfg("api_base")).filter(|b| !b.is_empty()).unwrap_or_else(|| "set api_base".into());
        return format!("{base} · {}", if key.is_empty() { "no API key" } else { &key });
    }
    let kind = meta.get("auth").and_then(Value::as_str).unwrap_or("");
    if kind == "chatgpt" || (kind.is_empty() && crate::runtime::agent::plan_signs(config)) {
        format!("Using ChatGPT plan · Manage usage: {}", crate::runtime::auth::USAGE_URL)
    } else if !key.is_empty() {
        format!("Using {key}{via}")
    } else if kind == "api_key" {
        format!("Using an API key{via}")
    } else if unnamed {
        format!("No API key{via}: --api-key-env names one")
    } else {
        "Not signed in: /login, or set OPENAI_API_KEY".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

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
    fn offline_renderer_matches_upstream_for_every_event_sequence() {
        let cases: Vec<Value> = serde_json::from_str(include_str!("../tests/data/renderer.json")).unwrap();
        let mut differences = Vec::new();
        for case in &cases {
            let buf = Buf::default();
            let mut r = Renderer::new(Box::new(buf.clone()), false);
            r.width = case["width"].as_u64().map(|n| n as usize);
            r.thinking = case["thinking"].as_str().unwrap().to_owned();
            r.live = case["live"] == true;
            for event in case["events"].as_array().unwrap() {
                r.observe(event[0].as_str().unwrap(), &event[1]);
            }
            if case["interrupt"] == true {
                r.interrupted();
            } else {
                r.settle();
                r.close_line();
            }
            let actual = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
            if actual != case["text"].as_str().unwrap() {
                differences.push(format!("{}: {actual:?}, expected {}", case["name"], case["text"]));
            }
        }
        assert!(differences.is_empty(), "{}", differences.join("\n"));
    }

    #[test]
    fn a_spinner_whose_paint_panics_stops_without_a_panic() {
        // a bug in painting a frame ends the spinner's thread with its stream's lock held: stopping it (also as
        // the renderer is dropped) must not panic in turn
        let paint: Paint = Arc::new(|_: char, _: &str| -> String { panic!("a bug in painting") });
        let mut sp = Spinner::new(Box::new(Buf::default()), true, paint);
        sp.start("thinking");
        std::thread::sleep(Duration::from_millis(400));
        sp.stop();
    }

    #[test]
    fn the_spinner_turns_in_place_and_clears_its_line_when_it_stops() {
        let buf = Buf::default();
        let paint: Paint = Arc::new(|c, w| format!("<{c}>{w}"));
        let mut sp = Spinner::new(Box::new(buf.clone()), true, paint);
        sp.start("thinking");
        std::thread::sleep(Duration::from_millis(400));
        sp.start("running"); // a new label: the line is cleared, the pen starts again from its first frame
        std::thread::sleep(Duration::from_millis(200));
        sp.stop();
        assert_eq!(sp.label, None);
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let draws: Vec<&str> = text.split('\r').filter(|d| !d.is_empty()).collect();
        assert!(draws.len() >= 4, "{text:?}");
        let thinking = draws.iter().take_while(|d| d.contains("thinking")).count();
        assert!(thinking >= 2, "{text:?}");
        for (i, d) in draws[..thinking].iter().enumerate() {
            assert_eq!(*d, format!("<{}>thinking… 0s\x1b[K", FRAMES[i]));
        }
        assert_eq!(draws[thinking], "\x1b[K"); // the line cleared between the two
        assert_eq!(draws[thinking + 1], "<◜>running… 0s\x1b[K");
        assert_eq!(*draws.last().unwrap(), "\x1b[K");
        assert!(text.ends_with("\r\x1b[K"));
    }

    #[test]
    fn a_spinner_off_a_terminal_draws_nothing() {
        let buf = Buf::default();
        let mut sp = Spinner::new(Box::new(buf.clone()), false, Arc::new(|c, w| format!("{c} {w}")));
        sp.start("thinking");
        assert_eq!(sp.label.as_deref(), Some("thinking"));
        std::thread::sleep(Duration::from_millis(300));
        sp.stop();
        drop(sp);
        assert!(buf.0.lock().unwrap().is_empty());
    }

    #[test]
    fn the_spinner_is_painted_in_the_themes_colours_as_far_as_the_terminal_shows_them() {
        // Python's Renderer.paint_spinner: the pen in the accent, the words dim, through rich for the colour system
        let py: Value = serde_json::from_str(include_str!("../tests/data/spinner.json")).unwrap();
        let code = |hex: &str, system: &str| -> String {
            let case = py["codes"].as_array().unwrap().iter().find(|c| c[0] == hex).unwrap();
            let x = case[1][system].as_str().unwrap();
            x[..x.find('x').unwrap()].to_string()
        };
        for (p, name) in [(&crate::meter::DARK, "dark"), (&crate::meter::LIGHT, "light")] {
            for (system, key) in [
                (rich::ColorSystem::Standard, "standard"),
                (rich::ColorSystem::EightBit, "256"),
                (rich::ColorSystem::TrueColor, "truecolor"),
            ] {
                let got = paint_spinner(p, Some(system))('◝', "running… 1m 05s");
                let want = format!("{}◝\x1b[0m {}running… 1m 05s\x1b[0m", code(p.accent, key), code(p.dim, key));
                assert_eq!(got, want, "{name} in {key}");
            }
            assert_eq!(paint_spinner(p, None)('◝', "running… 3s"), "◝ running… 3s");
        }
    }

    #[test]
    fn the_spinner_says_what_the_model_does_where_python_starts_and_stops_it() {
        // Python's Renderer.__call__: thinking from each call, running under a bash call, stopped by anything
        // printed, thinking again once a reasoning title is printed or a streamed item ends with more to come
        let mut r = Renderer::new(Box::new(Buf::default()), false);
        let label = |r: &Renderer| r.spinner.label.clone();
        let stream = |r: &mut Renderer, event: &str, delta: &str| {
            r.observe("stream", &json!({"event": event, "data": {"delta": delta}}));
        };
        r.observe("model_call", &json!({"turn": 1}));
        assert_eq!(label(&r).as_deref(), Some("thinking"));
        stream(&mut r, "response.reasoning_summary_part.added", "");
        stream(&mut r, "response.reasoning_summary_text.delta", "**Planning**\n\nfirst steps");
        stream(&mut r, "response.reasoning_summary_part.done", "");
        assert_eq!(label(&r).as_deref(), Some("thinking")); // the title stays active until the step settles
        assert_eq!(r.title.as_deref(), Some("Planning"));
        stream(&mut r, "response.output_text.delta", "Looking");
        assert_eq!(label(&r), None);
        stream(&mut r, "response.output_item.done", "");
        assert_eq!(label(&r).as_deref(), Some("thinking"));
        let args = json!({"command": "ls", "description": "List files"});
        r.observe("tool_start", &json!({"name": "bash", "args": args}));
        assert_eq!(label(&r).as_deref(), Some("running"));
        r.observe("tool_end", &json!({"name": "bash", "args": args, "result": "a\n[exit 0, 0.0s]"}));
        assert_eq!(label(&r), None);
        r.observe("compaction_start", &json!({}));
        assert_eq!(label(&r).as_deref(), Some("compacting context"));
        r.observe("compaction", &json!({"tokens_before": 9000, "estimated_tokens_after": 1000}));
        assert_eq!(label(&r).as_deref(), Some("thinking"));
        r.observe("retry", &json!({"reason": "HTTP 429", "status": 429, "wait_s": 2, "attempt": 1}));
        assert_eq!(label(&r).as_deref(), Some("thinking"));
        r.observe("model_call", &json!({"turn": 2}));
        stream(&mut r, "response.output_text.delta", "Done.\n");
        stream(&mut r, "response.completed", "");
        assert_eq!(label(&r), None); // the reply has ended: nothing more to wait for
        r.observe("model_call", &json!({"turn": 3}));
        r.close_line();
        assert_eq!(label(&r), None);
    }

    #[test]
    fn the_footer_shows_what_python_shows() {
        // A session's config (over the defaults) and meta, and what Python's ui.footer_parts and ui.context_share
        // returned for them (upstream 1abb49f): the model and effort, the share of the window, the cost
        let cases = [
            (
                json!({"model": "claude-opus-5-5", "reasoning_effort": "high", "context_window": 1000000}),
                json!({"last_context_tokens": 120000, "input_tokens": 1000, "cost_usd": 0.4}),
                "claude-opus-5-5 · high",
                Some(0.12),
                "$0.40",
            ),
            (
                json!({"model": "gpt-6.1-sol", "reasoning_effort": "high", "context_window": 500000}),
                json!({"last_context_tokens": 1000, "input_tokens": 1000, "cost_usd": 0.004}),
                "gpt-6.1-sol · high",
                Some(0.002),
                "",
            ),
            (
                json!({"model": "gpt-6.1-sol", "reasoning_effort": "low", "context_window": null}),
                json!({"last_context_tokens": 1000, "input_tokens": 1000, "cost_usd": 2.0}),
                "gpt-6.1-sol · low",
                None,
                "$2.00",
            ),
            (
                json!({"model": "m", "context_window": 1000}),
                json!({"last_context_tokens": 5000, "input_tokens": 10, "cost_usd": 0.5, "auth": "chatgpt"}),
                "m · high",
                Some(1.0),
                "≈$0.50",
            ),
            (
                json!({"model": "m", "reasoning_effort": "none", "context_window": 1000}),
                json!({"input_tokens": 0, "cost_usd": 0.0}),
                "m · none",
                None,
                "",
            ),
            (
                json!({"model": "m", "reasoning_effort": "max", "context_window": 1000}),
                json!({"last_context_tokens": 10, "input_tokens": 10, "cost_usd": 0.02, "cost_known": false}),
                "m · max",
                Some(0.01),
                "",
            ),
            (
                json!({"model": "m", "reasoning_effort": null, "context_window": 0}),
                json!({"last_context_tokens": 10, "cost_usd": 0.01, "input_tokens": 5}),
                "m · None",
                None,
                "$0.01",
            ),
        ];
        for (cfg, meta, model, level, tail) in cases {
            let mut c = crate::runtime::agent::default_config();
            c.extend(cfg.as_object().unwrap().clone());
            let f = footer_of(&c, meta.as_object().unwrap());
            assert_eq!((f.model.as_str(), f.level, f.tail.as_str()), (model, level, tail), "{cfg} {meta}");
        }
    }

    #[test]
    fn the_goodbye_line_says_what_the_session_used() {
        // What Python's Interactive.goodbye returned for the same meta (upstream 1abb49f).
        let cases = [
            (json!({"input_tokens": 0, "output_tokens": 0, "cost_usd": 0.0}), ""),
            (json!({"input_tokens": 1000, "output_tokens": 50, "cost_usd": 0.0}), " · 1.0K in · 50 out · $0.00"),
            (
                json!({"input_tokens": 2_500_000, "output_tokens": 12_345, "cost_usd": 3.456}),
                " · 2.5M in · 12.3K out · $3.46",
            ),
            (
                json!({"input_tokens": 999, "output_tokens": 1001, "cost_usd": 0.004, "auth": "chatgpt"}),
                " · 999 in · 1.0K out · ≈$0.00",
            ),
            (
                json!({"input_tokens": 48_200, "output_tokens": 0, "cost_usd": 1.0, "cost_known": false}),
                " · 48.2K in · 0 out",
            ),
        ];
        for (meta, used) in cases {
            let want =
                format!("Session saved{used} · freehand -c resumes it here (or --resume 20261211-000000-abcdef)");
            assert_eq!(goodbye_text(meta.as_object().unwrap(), "20261211-000000-abcdef"), want);
        }
    }

    #[test]
    fn notes() {
        assert_eq!(kfmt(48200.0), "48.2K");
        assert_eq!(kfmt(999.0), "999");
        assert_eq!(
            edit_note(&json!({"tokens_before": 48200, "tokens_after_est": 9640})),
            "48.2K → ≈9.6K tokens (-80%)"
        );
        assert_eq!(
            edit_note(&json!({"before": 10, "after": 4, "images_before": 2, "images_after": 1})),
            "10 → 4 items · -1 image"
        );
        let mut data = json!({"tokens_before": 48200, "estimated_tokens_after": 9640, "fallback": false});
        assert_eq!(compaction_note(&data), "Context compacted: 48,200 → ~9,640 tokens; original transcript archived");
        assert_eq!(compaction_note(&json!({"error":"failed"})), "Context compaction skipped: failed");
        data["fallback"] = json!(true);
        assert_eq!(
            compaction_note(&data),
            "Context nearly full, compacted as a fallback: 48,200 → ~9,640 tokens; original transcript archived"
        );
        assert_eq!(viewed_note(&[json!({"w": 1400, "h": 954}), json!({"kb": 12})]), "2 images · 1400×954, 12 KB");
    }

    #[test]
    fn json_events() {
        let buf = Buf::default();
        let mut j = JsonEvents { out: buf.clone() };
        j.observe("stream", &json!({"event": "response.output_text.delta", "data": {"delta": "hé"}}));
        j.observe("stream", &json!({"event": "response.completed", "data": {}}));
        j.observe("tool_start", &json!({"name": "bash", "args": {"command": "ls"}, "output": "/x"}));
        j.observe("transcript_edit", &json!({"when": "mid-turn", "before": 3}));
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            text,
            "{\"type\": \"text\", \"delta\": \"hé\"}\n{\"type\": \"tool_start\", \"name\": \"bash\", \"args\": \
                {\"command\": \"ls\"}}\n\
{\"type\": \"context_edit\", \"when\": \"mid-turn\", \"before\": 3}\n"
        );
    }

    // What the Python Freehand's ui.Renderer printed, 40 cells wide, for the same events (upstream 1abb49f).
    const A: &str = concat!(
        " ├─ Here is the plan:\n",
        " │\n",
        " │  - one\n",
        " │  - two\n",
        " │\n",
        " │  ls -la\n",
        " │\n",
        " │  Done, with a line long enough to\n",
        " │  wrap at forty cells.\n",
    );
    const B: &str = concat!(
        "\n",
        " › hi                                   \n",
        "   there                                \n",
        " │\n",
        " ├─ hello world\n",
        " │\n",
        " ╰─ ✓ Worked for 5s\n",
        "\n",
        " › line 1                               \n",
        "   line 2                               \n",
        "   line 3                               \n",
        "   line 4                               \n",
        "   line 5                               \n",
        "   line 6                               \n",
        "   … 5 more lines                       \n",
        "   line 12                              \n",
        "   line 13                              \n",
        "   line 14                              \n",
        " │\n",
        " ╰─ Interrupted · tell the model what to\n",
        "    do instead\n",
        "\n",
        " › xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n",
        "   xxxxxxxxxxxxx                        \n",
        " │\n",
        " ╰─ error: boom\n",
    );
    const C: &str = concat!(
        " › go                                   \n",
        " │\n",
        " ├─ first\n",
        " │\n",
        " ├─ second\n",
        " │\n",
        " › queued note                          \n",
        " │\n",
        " ├─ third\n",
        " │\n",
        " ╰─ ✓ Worked for 1m 05s\n",
    );

    /// What a renderer 40 cells wide prints for what *f* does.
    fn shown(live: bool, f: impl FnOnce(&mut Renderer)) -> String {
        let buf = Buf::default();
        let mut r = Renderer::new(Box::new(buf.clone()), false);
        r.width = Some(40);
        r.live = live;
        f(&mut r);
        let out = buf.0.lock().unwrap().clone();
        String::from_utf8(out).unwrap()
    }

    /// A model call that streams *parts* as reply text.
    fn call(r: &mut Renderer, parts: &[&str]) {
        r.observe("model_call", &json!({"turn": 1}));
        for t in parts {
            r.observe("stream", &json!({"event": "response.output_text.delta", "data": {"delta": t}}));
        }
        for event in ["response.output_item.done", "response.completed"] {
            r.observe("stream", &json!({"event": event, "data": {}}));
        }
    }

    #[test]
    fn a_reply_hangs_off_the_thread_a_markdown_block_at_a_time() {
        let text = shown(false, |r| {
            let parts = [
                "Here is the ",
                "plan:\n\n- one\n- two",
                "\n\n```sh\nls -la\n```\n",
                "Done, with a line long enough to wrap at forty cells.",
            ];
            call(r, &parts);
            r.close_line();
        });
        assert_eq!(text, A);
    }

    #[test]
    fn a_turn_opens_with_the_message_on_a_band_and_closes_with_its_receipt() {
        let text = shown(true, |r| {
            r.mark_printed(); // the welcome
            r.user("hi\nthere", &[]);
            call(r, &["hello ", "world"]);
            r.end_turn("replied", "hello world", 5.0);
            let long: Vec<String> = (1..15).map(|i| format!("line {i}")).collect();
            r.user(&long.join("\n"), &[]);
            r.interrupted();
            r.user(&"x".repeat(50), &[]);
            r.close_turn(vec![seg("error: boom", "err")]);
        });
        assert_eq!(text, B);
    }

    #[test]
    fn an_answer_is_indented_under_its_command_and_beside_the_thread_while_a_turn_is_open() {
        let text = shown(true, |r| {
            r.command("/model");
            r.info("/model runs once the model is done", "dim");
            r.user("go", &[]);
            r.info("Not sent: later · back in the input", "dim");
        });
        let band = format!(" › go{}", " ".repeat(35));
        let want = format!(
            " › /model\n  /model runs once the model is done\n\n{band}\n │  Not sent: later · back in the input\n"
        );
        assert_eq!(text, want);
    }

    #[test]
    fn each_model_call_replies_on_a_branch_of_its_own_and_a_delivered_message_joins_the_turn() {
        let text = shown(true, |r| {
            r.user("go", &[]);
            call(r, &["first"]);
            call(r, &["second"]);
            r.observe("delivered", &json!({"text": "queued note"}));
            call(r, &["third"]);
            r.end_turn("done", "third", 65.0);
        });
        assert_eq!(text, C);
    }

    #[test]
    fn durations_read_as_in_python() {
        let shown: Vec<String> = [0.0, 5.9, 65.0, 3599.0, 3700.0].into_iter().map(duration).collect();
        assert_eq!(shown, ["0s", "5s", "1m 05s", "59m 59s", "1h 01m"]);
    }

    #[test]
    fn a_reply_that_was_not_streamed_is_printed_once() {
        let buf = Buf::default();
        let mut r = Renderer::new(Box::new(buf.clone()), false);
        // a service that sends the finished message without text deltas
        r.observe("model_call", &json!({"turn": 1}));
        r.observe("stream", &json!({"event": "response.output_item.done", "data": {}}));
        r.observe("stream", &json!({"event": "response.completed", "data": {}}));
        r.finish_reply("Fertig");
        // a streamed reply is not printed a second time
        r.observe("model_call", &json!({"turn": 2}));
        r.observe("stream", &json!({"event": "response.output_text.delta", "data": {"delta": "Streamed"}}));
        r.observe("stream", &json!({"event": "response.completed", "data": {}}));
        r.finish_reply("Streamed");
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert_eq!(text, " ├─ Fertig\n\n ├─ Streamed\n");
    }

    #[test]
    fn clean_keeps_text_newlines_and_tabs_but_no_terminal_sequences() {
        let text = "a\x1b[2Jb\x1b]52;c;cGFzdGVk\x1b\\c\x1b]8;;https://evil.example\x1b\\link\x1b]8;;\x1b\\";
        assert_eq!(clean(text), "abclink");
        assert_eq!(clean("one\ntwo\tthree"), "one\ntwo\tthree");
        assert_eq!(clean("\x1b]52;c;never ended"), "]52;c;never ended");
        // the same sequences with the one-character (8-bit) forms of ESC [, ESC ] and ESC \
        assert_eq!(clean("a\u{9b}2Jb\u{9d}52;c;cGFzdGVk\u{9c}c\u{9d}0;title\x07d\u{85}"), "abcd");
        assert_eq!(clean("é à 標題 \u{a0}"), "é à 標題 \u{a0}");
    }

    #[test]
    fn escapes_in_a_reply_and_a_command_are_shown_as_text() {
        let buf = Buf::default();
        let mut r = Renderer::new(Box::new(buf.clone()), false);
        r.thinking = "full".into();
        let delta =
            |r: &mut Renderer, kind: &str, t: &str| r.observe("stream", &json!({"event": kind, "data": {"delta": t}}));
        delta(&mut r, "response.reasoning_summary_text.delta", "**Pl\x1b[2Jan**\nlook\x1b[H here");
        // a sequence that arrives in parts is left out whole
        for t in [
            "A \x1b",
            "[2",
            "J\u{9b}",
            "2Jreply \x1b]8;;https://evil.example\x1b",
            "\\link\x1b]52;c;cGFz",
            "dGVk\x07.\n",
        ] {
            delta(&mut r, "response.output_text.delta", t);
        }
        // one that never ends is text: nothing of the reply is lost
        delta(&mut r, "response.output_text.delta", "end \x1b]52;open");
        r.observe("stream", &json!({"event": "response.completed", "data": {}}));
        let args = json!({"command": "echo \x1b[2Jhi", "description": "Say\x1b[2J hi"});
        r.observe("tool_start", &json!({"name": "bash", "args": args}));
        r.observe("tool_end", &json!({"name": "bash", "result": "\x1b[31mhi\x1b[0m\n[exit 0, 0.0s]"}));
        r.observe("model_call", &json!({"turn": 2}));
        r.finish_reply("Do\x1b[2Jne");
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(!text.contains('\x1b') && !text.contains(['\x07', '\u{9b}']), "{text:?}");
        assert!(text.contains(" ├─ A reply link. end ]52;open\n"), "{text:?}");
        assert!(text.contains(" ◇ Plan\n │ look here\n"), "{text:?}");
        assert!(text.contains(" ├─ $ echo hi\n │    hi\n\n ├─ Done\n"), "{text:?}");
    }

    #[test]
    fn renderer_shows_commands_and_both_ends_of_long_outputs() {
        let buf = Buf::default();
        let mut r = Renderer::new(Box::new(buf.clone()), false);
        r.observe("stream", &json!({"event": "response.output_text.delta", "data": {"delta": "Looking."}}));
        r.observe("tool_start", &json!({"name": "bash", "args": {"command": "ls", "description": "List files"}}));
        let out: String = (1..=8).map(|i| format!("f{i}\n")).collect::<String>() + "[exit 0, 0.0s]";
        r.observe("tool_end", &json!({"name": "bash", "result": out}));
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            text,
            " ├─ Looking.\n\n ├─ $ ls\n │    f1\n │    f2\n │    f3\n │    … +3 lines\n │    f7\n │    f8\n"
        );
    }

    // tests/test_tui_fixes.py: test_a_retry_counts_down_and_says_what_the_service_said
    #[test]
    fn a_retry_counts_down_and_says_what_the_service_said() {
        let mut r = Renderer::new(Box::new(Buf::default()), false);
        r.live = true;
        let now = crate::util::now();
        r.observe("model_call", &json!({"turn": 1}));
        r.observe(
            "retry",
            &json!({"reason": "HTTP 429", "status": 429, "wait_s": 8, "attempt": 1,
                "detail": "Rate limit reached for requests"}),
        );
        let doing = r.doing(crate::util::now());
        assert!(doing.starts_with("Retrying in 8s · HTTP 429: Rate limit reached"), "{doing}");
        r.retry_until = now - 1.0;
        assert!(r.doing(now).starts_with("Retrying now"));
        r.observe("model_call", &json!({"turn": 1}));
        assert_eq!(r.doing(now), "Thinking");
        r.phase_t0 = now - 30.0; // half a minute and not a byte back
        r.server = "127.0.0.1:4000".into();
        assert_eq!(r.doing(now), "Waiting for 127.0.0.1:4000 to answer");
        r.observe("stream", &json!({"event": "response.created", "data": {}}));
        assert_eq!(r.doing(now), "Thinking"); // it answered: the model thinks
    }

    #[test]
    fn only_headless_runs_print_retries_and_every_mode_keeps_the_context_edit() {
        for live in [false, true] {
            let buf = Buf::default();
            let mut r = Renderer::new(Box::new(buf.clone()), false);
            r.live = live;
            r.observe("model_call", &json!({"turn": 1}));
            r.observe("retry", &json!({"reason": "HTTP 429", "status": 429, "wait_s": 8, "attempt": 1}));
            r.observe("transcript_edit", &json!({"when": "mid-turn", "before": 3, "after": 1}));
            let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
            assert_eq!(text.contains("⚠ HTTP 429; retrying in 8.0s (attempt 2)"), !live, "{text:?}");
            assert!(text.contains(" ◆ The model edited its own context · 3 → 1 items"), "{text:?}");
        }
    }

    #[test]
    fn a_command_a_stop_or_a_broken_turn_left_running_is_not_running_in_the_next_turn() {
        // a stopped bash call has no tool_end; Python's Renderer.interrupted keeps it, so its activity line says
        // "Running" through the next turn until the next command ends
        let mut r = Renderer::new(Box::new(Buf::default()), false);
        r.live = true;
        let now = crate::util::now();
        let start = |r: &mut Renderer| {
            r.observe("model_call", &json!({"turn": 1}));
            let args = json!({"command": "sleep 60"});
            r.observe("tool_start", &json!({"name": "bash", "args": args, "output": "/nonexistent/t001_c1.txt"}));
            assert_eq!(r.doing(now), "Running");
        };
        start(&mut r);
        r.interrupted();
        r.observe("model_call", &json!({"turn": 2}));
        r.observe("stream", &json!({"event": "response.output_text.delta", "data": {"delta": "Hi"}}));
        assert_eq!(r.doing(now), "Writing");
        assert!(r.running(now).is_none());
        // a turn that broke off (a panic in the worker) says nothing more: the next one starts clean
        start(&mut r);
        r.start_turn();
        assert_eq!(r.doing(now), "Thinking");
        assert!(r.running(now).is_none());
    }

    #[test]
    fn a_retry_says_what_went_wrong_in_a_few_words_as_python_does() {
        let mut r = Renderer::new(Box::new(Buf::default()), false);
        r.server = "127.0.0.1:4000".into();
        let why = |r: &mut Renderer, data: Value| {
            r.retried(&data, false);
            r.retrying.clone().unwrap()
        };
        let data = json!({"reason": "connection refused", "attempt": 2, "max_retries": 5, "layer": "connection",
            "waiting_for_network": true});
        assert_eq!(
            why(&mut r, data),
            "Waiting for network · connection refused: is the server running at 127.0.0.1:4000? · connection retry 2/5"
        );
        assert_eq!(why(&mut r, json!({"reason": "the stream was cut", "attempt": 1})), "connection cut · attempt 2");
        assert_eq!(
            why(
                &mut r,
                json!({"reason": "the model sent an empty reply", "status": null, "attempt": 1,
            "max_retries": 2, "layer": "empty"})
            ),
            "the model sent an empty reply · empty retry 1/2"
        );
        r.observe("transport_fallback", &json!({"message": "Falling back to HTTPS", "detail": "closed"}));
        assert_eq!(r.retrying.as_deref(), Some("Falling back to HTTPS: closed"));
    }

    #[test]
    fn the_activity_follows_the_reasoning_title_the_reply_and_the_command() {
        let buf = Buf::default();
        let mut r = Renderer::new(Box::new(buf.clone()), false);
        r.live = true;
        let now = crate::util::now();
        r.observe("model_call", &json!({"turn": 1}));
        let reasoning = |r: &mut Renderer, event: &str, delta: &str| {
            r.observe("stream", &json!({"event": event, "data": {"delta": delta}}))
        };
        reasoning(&mut r, "response.reasoning_summary_text.delta", "**Clarifying");
        assert_eq!(r.doing(now), "Thinking"); // not a whole title yet
        reasoning(&mut r, "response.reasoning_summary_text.delta", " the task**\n\nIt asks for");
        assert_eq!(r.doing(now), "Clarifying the task");
        reasoning(&mut r, "response.reasoning_summary_part.added", "");
        assert_eq!(r.doing(now), "Thinking");
        reasoning(&mut r, "response.reasoning_summary_text.delta", "No title here\nand more");
        reasoning(&mut r, "response.reasoning_summary_part.done", "");
        assert_eq!(r.doing(now), "No title here"); // a summary without one gets its first line once complete
        reasoning(&mut r, "response.output_text.delta", "Hello there");
        let streamed = ["**Clarifying", " the task**\n\nIt asks for", "No title here\nand more", "Hello there"];
        assert_eq!((r.doing(now).as_str(), r.stream_chars), ("Writing", streamed.concat().chars().count()));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t001_c1.txt");
        std::fs::write(&file, "$ make test\nbuilding\n\n  \n50%\r100%\r\n").unwrap();
        let args = json!({"command": "make test"});
        r.observe("tool_start", &json!({"name": "bash", "args": args, "output": file.to_string_lossy()}));
        assert_eq!(r.doing(now), "Running");
        let (command, _, tail) = r.running(now).unwrap();
        // without the "$ command" line and blank ones; of a line rewritten in place, what it says last
        assert_eq!((command.as_str(), tail), ("make test", vec!["building".to_string(), "100%".to_string()]));
        std::fs::write(&file, "$ make test\n1\n2\n3\n4\n5\n6\n").unwrap();
        assert_eq!(r.live_tail(TAIL_LINES, now + 0.2), ["3", "4", "5", "6"]); // read again a fifth of a second on
        r.observe("tool_end", &json!({"name": "bash", "args": args, "result": "[exit 0, 0.1s]"}));
        assert!(r.running(now).is_none());
        assert_eq!(r.doing(now), "Thinking");
    }

    #[test]
    fn ctrl_o_expands_and_collapses_long_user_shell_output_without_model_commands() {
        let log = Arc::new(crate::tui::ScreenLog::default());
        let mut r = Renderer::new(Box::new(Buf::default()), true);
        r.log = Some(log.clone());
        let out: String = (0..80).map(|i| format!("shell-line-{i:02}\n")).collect();
        r.shell("seq 0 79", 0, &out);

        let folded = log.lines().join("\n");
        assert!(folded.contains("shell-line-00"), "missing head: {folded}");
        assert!(folded.contains("shell-line-79"), "missing tail: {folded}");
        assert!(!folded.contains("shell-line-40"), "expected folded middle: {folded}");

        assert!(log.toggle_commands());
        let expanded = log.lines().join("\n");
        assert!(expanded.contains("shell-line-40"), "ctrl+o must expand ! shell output: {expanded}");

        assert!(!log.toggle_commands());
        let refolded = log.lines().join("\n");
        assert!(!refolded.contains("shell-line-40"), "ctrl+o must collapse ! shell output: {refolded}");
    }
}
