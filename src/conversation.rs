//! A session as a conversation for a window: the person's messages, the model's work between them (reasoning,
//! commands and their output, context edits) and its replies.
//!
//! The history comes from the session's journal, as the Markdown export reads it, so it includes what the model later
//! removed from its own context. A running turn is added event by event from the agent's observer. Nothing here
//! draws: the window (src/gui) shows a `Conversation`, and the tests check it without a window.

use crate::questions;
use crate::render::{compaction_note, edit_note, viewed_note};
use crate::session;
use crate::util::truthy;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Lines of a command's output kept for display; the full output stays in log/outputs/.
pub const OUTPUT_LINES: usize = 400;

#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    /// A message from the person. `queued`: sent while the model worked. `shared`: output of a command they ran.
    User { text: String, queued: bool, shared: bool },
    /// What the model did between two messages.
    Work(Work),
    /// Text from the model: its reply, or what it said between commands.
    Reply(String),
    /// A line from the harness: an interruption or an error.
    Note { text: String, error: bool },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Work {
    pub steps: Vec<Step>,
    /// Seconds since the epoch of the start, and of the end once the model has replied.
    pub started: f64,
    pub ended: Option<f64>,
}

impl Work {
    /// "Worked for 22s", "Worked for 3m 5s"; "Working" while it runs.
    pub fn label(&self, now: f64) -> String {
        let secs = (self.ended.unwrap_or(now) - self.started).max(0.0).round() as i64;
        let time = if secs < 60 { format!("{secs}s") } else { format!("{}m {}s", secs / 60, secs % 60) };
        if self.ended.is_some() {
            format!("Worked for {time}")
        } else {
            format!("Working · {time}")
        }
    }

    pub fn commands(&self) -> usize {
        self.steps.iter().filter(|s| matches!(s, Step::Command { .. })).count()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// A reasoning summary: its "**Title**" and the paragraph after it.
    Thought { title: String, body: String },
    /// A bash call. `status` is "exit 0, 0.4s" once it returned, None while it runs.
    Command { description: String, command: String, output: String, status: Option<String> },
    /// A context edit, a retry or a compaction, as one line.
    Event { text: String, warn: bool },
}

/// Split a reasoning summary into its title and body: "**Title**\n\nbody".
pub fn split_thought(text: &str) -> (String, String) {
    let text = text.trim();
    match text.strip_prefix("**").and_then(|r| r.split_once("**")) {
        Some((t, rest)) => (t.trim().to_string(), rest.trim().to_string()),
        None => {
            let first: String = text.lines().next().unwrap_or("").chars().take(100).collect();
            let body = text[first.len().min(text.len())..].trim().to_string();
            (first, body)
        }
    }
}

/// A tool result as the runtime returns it, "output…\n[exit 0, 0.4s]", split into the output and "exit 0, 0.4s".
pub fn split_result(result: &str) -> (String, String) {
    let trimmed = result.trim_end_matches('\n');
    match trimmed.rsplit_once('\n') {
        Some((body, last)) if last.starts_with('[') && last.ends_with(']') => {
            (body.to_string(), last[1..last.len() - 1].to_string())
        }
        None if trimmed.starts_with('[') && trimmed.ends_with(']') => {
            (String::new(), trimmed[1..trimmed.len() - 1].to_string())
        }
        _ => (trimmed.to_string(), String::new()),
    }
}

fn clip_lines(text: &str, limit: usize) -> String {
    let total = text.lines().count();
    if total <= limit {
        return text.to_string();
    }
    let half = limit / 2;
    let mut out = String::with_capacity(text.len().min(8192));
    for (i, line) in text.lines().enumerate() {
        if i < half {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(line);
        } else if i == half {
            use std::fmt::Write;
            let _ = write!(out, "\n… {} lines …\n", total - limit);
        }
        if i >= total - half {
            if i > total - half {
                out.push('\n');
            }
            out.push_str(line);
        }
    }
    out
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// The questions the model asked, then what the person answered, each as one line of the work.
fn asked(args: &Value) -> Vec<Step> {
    let titles = args["questions"].as_array().into_iter().flatten().map(|q| s(q, "title"));
    titles.map(|t| Step::Event { text: format!("Asked: {t}"), warn: false }).collect()
}

fn answered(data: &Value, result: &str) -> Vec<Step> {
    let event = |text| Step::Event { text, warn: false };
    let known = data["answers"].as_array().cloned().unwrap_or_else(|| questions::answered(result));
    if !known.is_empty() {
        return known.iter().map(|a| event(format!("{} → {}", s(a, "question"), s(a, "answer")))).collect();
    }
    match questions::receipt(result) {
        ("Skipped", _) => vec![event("You skipped the questions".into())],
        _ if data["status"] == "Skipped" => vec![event("You skipped the questions".into())],
        _ => vec![],
    }
}

fn edit_text(ev: &Value, before: &str, after: &str) -> String {
    if let Some(v) = ev.get("viewed").and_then(Value::as_array).filter(|v| !v.is_empty()) {
        return format!("The model viewed {}", viewed_note(v));
    }
    let who = if s(ev, "when") == "between turns" { "You edited" } else { "The model edited" };
    let mut e = ev.clone();
    if e.get("before").is_none() {
        e["before"] = ev.get(before).cloned().unwrap_or(Value::Null);
        e["after"] = ev.get(after).cloned().unwrap_or(Value::Null);
    }
    format!("{who} the context: {}", edit_note(&e))
}

#[derive(Debug, Clone, Default)]
pub struct Conversation {
    pub entries: Vec<Entry>,
    /// Stored local images by message index, including those sent mid-turn.
    pub pictures: HashMap<usize, Vec<PathBuf>>,
    /// The model is streaming text into the last entry, a Reply.
    replying: bool,
    /// Reasoning summary text that has not ended yet.
    thinking: String,
    /// The running turn streamed reply text (a reply sent whole is added when the turn ends).
    streamed: bool,
}

impl Conversation {
    /// The session's history from log/journal.jsonl (and task.md for a session started with a task).
    pub fn load(dir: &Path) -> Conversation {
        Self::history(dir, false)
    }

    pub(crate) fn history(dir: &Path, running: bool) -> Conversation {
        let mut c = Conversation::default();
        let (journal, pics) = crate::export::active_events_and_pictures(dir);
        let mut pictures = pics.into_iter();
        let outputs = crate::export::OutputReader::new(dir);
        let has_user = journal.iter().any(|ev| ev["kind"] == "user") || journal.iter().any(|e| e["kind"] == "rewind");
        if !has_user {
            if let Ok(task) = std::fs::read_to_string(dir.join("task.md")) {
                if !task.trim().is_empty() {
                    c.entries.push(Entry::User { text: session::user_text(&task), queued: false, shared: false });
                }
            }
        }
        let mut turn_start: Option<f64> = None;
        let mut command = None;
        for ev in journal {
            let ts = ev.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
            match s(&ev, "kind") {
                "user" => {
                    c.end_work(ts);
                    let shared = truthy(ev.get("context_only"));
                    if !shared {
                        if let Some(paths) = pictures.next().filter(|p| !p.is_empty()) {
                            c.pictures.insert(c.entries.len(), paths);
                        }
                    }
                    let text = if shared {
                        s(&ev, "text").to_string()
                    } else {
                        questions::said(&session::user_text(s(&ev, "text"))).to_string()
                    };
                    c.entries.push(Entry::User { text, queued: truthy(ev.get("queued")), shared });
                    turn_start = Some(ts);
                }
                "reasoning" => {
                    let (title, body) = split_thought(s(&ev, "text"));
                    c.work(turn_start.take().unwrap_or(ts)).steps.push(Step::Thought { title, body });
                }
                "assistant" if !s(&ev, "text").is_empty() => {
                    c.end_work(ts);
                    c.entries.push(Entry::Reply(s(&ev, "text").to_string()));
                    turn_start = Some(ts);
                }
                "tool_result" if ev["tool"] == questions::TOOL => {
                    c.work(turn_start.take().unwrap_or(ts)).steps.extend(answered(&Value::Null, s(&ev, "result")));
                }
                "tool_call" if ev["tool"] == questions::TOOL => {
                    let args: Value = serde_json::from_str(s(&ev, "args")).unwrap_or(Value::Null);
                    c.work(turn_start.take().unwrap_or(ts)).steps.extend(asked(&args));
                }
                "tool_call" => {
                    let args: Value = serde_json::from_str(s(&ev, "args")).unwrap_or(Value::Null);
                    command = args["command"].as_str().map(str::to_string);
                    let step = Step::Command {
                        description: s(&args, "description").to_string(),
                        command: s(&args, "command").to_string(),
                        output: String::new(),
                        status: None,
                    };
                    c.work(turn_start.take().unwrap_or(ts)).steps.push(step);
                }
                "tool_result" => {
                    let output =
                        outputs.read_clipped(s(&ev, "output"), command.take().as_deref(), 65_536).unwrap_or_default();
                    let num = |k: &str| ev.get(k).map(|v| v.to_string()).unwrap_or_else(|| "?".into());
                    let status = if truthy(ev.get("killed")) {
                        "killed (timeout)".to_string()
                    } else {
                        format!("exit {}, {}s", num("exit_code"), num("duration_s"))
                    };
                    c.finish_command(&output, status);
                }
                "transcript_edit" => {
                    let text = edit_text(&ev, "items_before", "items_after");
                    c.work(turn_start.take().unwrap_or(ts)).steps.push(Step::Event { text, warn: false });
                }
                "compaction" => {
                    let text = compaction_note(&ev);
                    c.work(turn_start.take().unwrap_or(ts)).steps.push(Step::Event { text, warn: false });
                }
                "interrupt" => {
                    c.end_work(ts);
                    c.entries.push(Entry::Note { text: "Interrupted".into(), error: false });
                }
                "turn_end" | "finish" => {
                    c.end_work(ts);
                    let status = s(&ev, "status");
                    if !["replied", "done", "interrupted", "cancelled"].contains(&status) && !status.is_empty() {
                        let summary = s(&ev, "summary");
                        let text = if status == "error" { summary.to_string() } else { format!("{status}: {summary}") };
                        if !matches!(c.entries.last(), Some(Entry::Note { text: t, .. }) if *t == text) {
                            c.entries.push(Entry::Note { text, error: status == "error" });
                        }
                    }
                }
                _ => {}
            }
        }
        if running {
            return c;
        }
        // a session that stopped mid-turn: the work has no end
        if let Some(Entry::Work(w)) = c.entries.last_mut() {
            if w.ended.is_none() {
                w.ended = w.started.into();
                for step in &mut w.steps {
                    if let Step::Command { status: status @ None, .. } = step {
                        *status = Some("stopped".into());
                    }
                }
            }
        }
        c
    }

    /// The open work block, started now when the last entry is not one.
    fn work(&mut self, started: f64) -> &mut Work {
        if !matches!(self.entries.last(), Some(Entry::Work(w)) if w.ended.is_none()) {
            self.entries.push(Entry::Work(Work { steps: vec![], started, ended: None }));
        }
        match self.entries.last_mut() {
            Some(Entry::Work(w)) => w,
            _ => unreachable!(),
        }
    }

    fn end_work(&mut self, ts: f64) {
        self.replying = false;
        if let Some(Entry::Work(w)) = self.entries.last_mut() {
            if w.ended.is_none() {
                w.ended = Some(ts);
            }
        }
    }

    fn finish_command(&mut self, output: &str, status: String) {
        if let Some(Entry::Work(w)) = self.entries.last_mut() {
            for step in w.steps.iter_mut().rev() {
                if let Step::Command { output: o, status: st @ None, .. } = step {
                    *o = clip_lines(output.trim_end_matches('\n'), OUTPUT_LINES);
                    *st = Some(status);
                    return;
                }
            }
        }
    }

    fn end_thought(&mut self, now: f64) {
        let text = std::mem::take(&mut self.thinking);
        if !text.trim().is_empty() {
            let (title, body) = split_thought(&text);
            self.work(now).steps.push(Step::Thought { title, body });
        }
    }

    /// The person sent a message; the turn starts.
    pub fn sent(&mut self, text: &str, queued: bool) {
        self.end_work(crate::util::now());
        self.entries.push(Entry::User { text: questions::said(text).to_string(), queued, shared: false });
        self.streamed = false;
    }

    /// The person ran a command and shared its output.
    pub fn shared(&mut self, text: &str) {
        self.end_work(crate::util::now());
        self.entries.push(Entry::User { text: text.to_string(), queued: false, shared: true });
    }

    /// One event of the running turn, as the agent's observer reports it.
    pub fn apply(&mut self, kind: &str, data: &Value, now: f64) {
        match kind {
            "model_call" => {
                self.end_thought(now);
                self.replying = false;
            }
            "stream" => {
                let delta = data.get("data").and_then(|d| d.get("delta")).and_then(Value::as_str).unwrap_or("");
                match s(data, "event") {
                    "response.output_text.delta" if !delta.is_empty() => {
                        self.end_thought(now);
                        if !self.replying {
                            self.end_work(now);
                            self.entries.push(Entry::Reply(String::new()));
                            self.replying = true;
                        }
                        self.streamed = true;
                        if let Some(Entry::Reply(t)) = self.entries.last_mut() {
                            t.push_str(delta);
                        }
                    }
                    "response.reasoning_summary_text.delta" => {
                        if self.thinking.is_empty() && !self.replying {
                            self.work(now); // show "Working" from the first reasoning on
                        }
                        self.thinking.push_str(delta)
                    }
                    "response.reasoning_summary_part.done" => self.end_thought(now),
                    "response.output_item.done" | "response.completed" => {
                        self.end_thought(now);
                        self.replying = false;
                    }
                    _ => {}
                }
            }
            "tool_start" if data["name"] == questions::TOOL => {
                self.end_thought(now);
                self.replying = false;
                self.work(now).steps.extend(asked(&data["args"]));
            }
            "tool_end" if data["name"] == questions::TOOL => {
                self.work(now).steps.extend(answered(data, s(data, "result")));
            }
            "tool_start" => {
                self.end_thought(now);
                self.replying = false;
                let args = &data["args"];
                let step = Step::Command {
                    description: s(args, "description").to_string(),
                    command: s(args, "command").to_string(),
                    output: String::new(),
                    status: None,
                };
                self.work(now).steps.push(step);
            }
            "tool_end" => {
                let result = data.get("result").and_then(Value::as_str).unwrap_or("");
                let (output, status) = split_result(result);
                self.finish_command(&output, status);
            }
            "retry" => {
                let text = format!(
                    "{}; retrying in {:.0}s",
                    s(data, "reason"),
                    data.get("wait_s").and_then(Value::as_f64).unwrap_or(0.0)
                );
                self.work(now).steps.push(Step::Event { text, warn: true });
            }
            "transcript_edit" => {
                let text = edit_text(data, "before", "after");
                self.work(now).steps.push(Step::Event { text, warn: false });
            }
            "compaction_start" => {
                self.work(now).steps.push(Step::Event { text: "Compacting the context…".into(), warn: false })
            }
            "compaction" => {
                let text = compaction_note(data);
                self.work(now).steps.push(Step::Event { text, warn: false });
            }
            "compaction_failed" => {
                let text = format!("The context was not compacted: {}", s(data, "error"));
                self.work(now).steps.push(Step::Event { text, warn: true });
            }
            "delivered" => {
                self.end_work(now);
                let text = questions::said(s(data, "text")).to_string();
                self.entries.push(Entry::User { text, queued: true, shared: false });
            }
            _ => {}
        }
    }

    /// The turn ended: close the work, and show a reply that was not streamed, or what went wrong.
    pub fn finished(&mut self, status: &str, summary: &str, now: f64) {
        self.end_thought(now);
        self.end_work(now);
        if let Some(Entry::Work(w)) = self.entries.last_mut() {
            for step in &mut w.steps {
                if let Step::Command { status: st @ None, .. } = step {
                    *st = Some("stopped".into());
                }
            }
        }
        match status {
            "replied" | "done" => {
                if !self.streamed && !summary.trim().is_empty() {
                    self.entries.push(Entry::Reply(summary.trim_end().to_string()));
                }
            }
            "interrupted" => self.entries.push(Entry::Note { text: summary.to_string(), error: false }),
            _ => self.entries.push(Entry::Note {
                text: if status == "error" { summary.to_string() } else { format!("{status}: {summary}") },
                error: status == "error",
            }),
        }
        self.streamed = false;
    }

    /// The model's latest text.
    pub fn last_reply(&self) -> Option<&str> {
        self.entries.iter().rev().find_map(|e| if let Entry::Reply(t) = e { Some(t.as_str()) } else { None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn delta(event: &str, text: &str) -> Value {
        json!({"event": event, "data": {"delta": text}})
    }

    #[test]
    fn results_and_thoughts_are_split() {
        assert_eq!(split_result("hi\n[exit 0, 0.1s]"), ("hi".into(), "exit 0, 0.1s".into()));
        assert_eq!(split_result("[exit 1, 0.0s]"), ("".into(), "exit 1, 0.0s".into()));
        assert_eq!(split_result("no tail"), ("no tail".into(), "".into()));
        assert_eq!(split_thought("**Plan** read the tests"), ("Plan".into(), "read the tests".into()));
        assert_eq!(split_thought("Just text\nmore"), ("Just text".into(), "more".into()));
    }

    #[test]
    fn a_streamed_turn_becomes_work_then_a_reply() {
        let mut c = Conversation::default();
        c.sent("add a function", false);
        c.apply("model_call", &json!({"turn": 1}), 100.0);
        c.apply("stream", &delta("response.reasoning_summary_text.delta", "**Look** at the code"), 100.5);
        c.apply("stream", &delta("response.reasoning_summary_part.done", ""), 101.0);
        let args = json!({"command": "ls", "description": "List files"});
        c.apply("tool_start", &json!({"name": "bash", "args": args}), 101.0);
        c.apply("tool_end", &json!({"name": "bash", "args": args, "result": "a.py\nb.py\n[exit 0, 0.0s]"}), 102.0);
        c.apply("model_call", &json!({"turn": 2}), 102.0);
        c.apply("stream", &delta("response.output_text.delta", "Added "), 110.0);
        c.apply("stream", &delta("response.output_text.delta", "it."), 111.0);
        c.apply("stream", &json!({"event": "response.completed", "data": {}}), 111.0);
        c.finished("replied", "Added it.", 112.0);

        assert_eq!(c.entries.len(), 3);
        assert_eq!(c.entries[0], Entry::User { text: "add a function".into(), queued: false, shared: false });
        let Entry::Work(w) = &c.entries[1] else { panic!("{:?}", c.entries[1]) };
        assert_eq!(w.steps[0], Step::Thought { title: "Look".into(), body: "at the code".into() });
        assert_eq!(
            w.steps[1],
            Step::Command {
                description: "List files".into(),
                command: "ls".into(),
                output: "a.py\nb.py".into(),
                status: Some("exit 0, 0.0s".into())
            }
        );
        assert_eq!(w.label(0.0), "Worked for 10s");
        assert_eq!(c.entries[2], Entry::Reply("Added it.".into()), "a streamed reply is not added twice");
    }

    #[test]
    fn a_reply_sent_whole_is_added_when_the_turn_ends() {
        let mut c = Conversation::default();
        c.sent("hi", false);
        c.apply("model_call", &json!({"turn": 1}), 1.0);
        c.finished("replied", "Hello.", 2.0);
        assert_eq!(c.entries.last(), Some(&Entry::Reply("Hello.".into())));
    }

    #[test]
    fn an_interrupted_command_is_marked_stopped() {
        let mut c = Conversation::default();
        c.sent("sleep", false);
        c.apply("tool_start", &json!({"name": "bash", "args": {"command": "sleep 30"}}), 1.0);
        c.finished("interrupted", "Interrupted", 2.0);
        let Entry::Work(w) = &c.entries[1] else { panic!() };
        assert!(matches!(&w.steps[0], Step::Command { status: Some(s), .. } if s == "stopped"));
        assert_eq!(c.entries[2], Entry::Note { text: "Interrupted".into(), error: false });
    }

    #[test]
    fn errors_and_queued_messages_are_shown() {
        let mut c = Conversation::default();
        c.sent("go", false);
        c.apply("retry", &json!({"reason": "HTTP 500", "wait_s": 2.0}), 1.0);
        c.apply("delivered", &json!({"text": "also this"}), 2.0);
        c.finished("error", "the key was rejected", 3.0);
        let Entry::Work(w) = &c.entries[1] else { panic!() };
        assert_eq!(w.steps[0], Step::Event { text: "HTTP 500; retrying in 2s".into(), warn: true });
        assert_eq!(c.entries[2], Entry::User { text: "also this".into(), queued: true, shared: false });
        assert_eq!(c.entries[3], Entry::Note { text: "the key was rejected".into(), error: true });
    }

    #[test]
    fn history_is_read_from_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::create_dir_all(d.join("log/outputs")).unwrap();
        std::fs::write(d.join("log/outputs/t001_c1.txt"), "$ ls\na.py\n").unwrap();
        let out = d.join("log/outputs/t001_c1.txt").to_string_lossy().into_owned();
        let lines = [
            json!({"ts": 10.0, "kind": "user", "text": "<context>\nx\n</context>\n\nlist files"}),
            json!({"ts": 11.0, "kind": "model_call"}),
            json!({"ts": 11.0, "kind": "reasoning", "text": "**Plan**\n\nlist them"}),
            json!({"ts": 11.5, "kind": "tool_call", "tool": "bash",
                   "args": "{\"command\": \"ls\", \"description\": \"List\"}"}),
            json!({"ts": 12.0, "kind": "tool_result", "tool": "bash", "exit_code": 0, "killed": false,
                   "duration_s": 0.0, "output": out}),
            json!({"ts": 20.0, "kind": "assistant", "text": "One file."}),
            json!({"ts": 20.0, "kind": "turn_end", "status": "replied", "summary": "One file."}),
            json!({"ts": 30.0, "kind": "user", "text": "$ make\nok", "context_only": true}),
            json!({"ts": 31.0, "kind": "user", "text": "thanks"}),
            json!({"ts": 32.0, "kind": "turn_end", "status": "error", "summary": "HTTP 401"}),
        ];
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        std::fs::write(d.join("log/journal.jsonl"), text.join("\n") + "\n").unwrap();
        let c = Conversation::load(d);
        assert_eq!(c.entries[0], Entry::User { text: "list files".into(), queued: false, shared: false });
        let Entry::Work(w) = &c.entries[1] else { panic!("{:?}", c.entries) };
        assert_eq!((w.started, w.ended), (10.0, Some(20.0)));
        assert_eq!(w.steps[0], Step::Thought { title: "Plan".into(), body: "list them".into() });
        assert!(matches!(&w.steps[1], Step::Command { output, status: Some(st), .. }
            if output == "a.py" && st == "exit 0, 0.0s"));
        assert_eq!(c.entries[2], Entry::Reply("One file.".into()));
        assert_eq!(c.entries[3], Entry::User { text: "$ make\nok".into(), queued: false, shared: true });
        assert_eq!(c.entries[5], Entry::Note { text: "HTTP 401".into(), error: true });
    }

    #[test]
    fn a_headless_session_starts_with_its_task() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("task.md"), "fix the bug\n").unwrap();
        let c = Conversation::load(dir.path());
        assert_eq!(c.entries, vec![Entry::User { text: "fix the bug".into(), queued: false, shared: false }]);
    }
}
