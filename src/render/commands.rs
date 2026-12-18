//! Consecutive shell calls occupy one print in the log. Only the last group can change. Its lock is always
//! released before asking the log for a redraw, since a resize can draw that group from the input thread.
use super::{clean, duration, gutter, leads, rich, seg, Line, Renderer, BRANCH, PIPE};
use crate::tui::{fit, ScreenLog};
use regex::Regex;
use serde_json::Value;
use std::sync::{Arc, Mutex, OnceLock};

const STOPPED: &str = "[stopped]";
const INDENT: &str = " │    ";

#[derive(Default)]
pub(super) struct Group {
    index: Option<usize>,
    calls: Arc<Mutex<Vec<Call>>>,
}

struct Call {
    command: String,
    kind: usize,
    timeout: Option<f64>,
    result: Option<String>,
    output: Option<String>,
}

impl Group {
    pub fn add(&mut self, log: Option<&ScreenLog>, args: &Value, output: Option<String>) {
        let command = clean(args["command"].as_str().unwrap_or(""));
        let call_kind = kind(&command);
        let timeout = args["timeout_s"].as_f64().or_else(|| args["timeout_s"].as_str()?.parse().ok());
        self.calls.lock().unwrap().push(Call {
            command,
            kind: call_kind,
            result: None,
            timeout,
            output: output.clone(),
        });
        let Some(log) = log else { return };
        if let Some(i) = self.index {
            log.update(i);
        } else {
            self.attach(log);
        }
        log.follow(self.index.unwrap(), output);
    }

    /// Add a completed replayed call without rendering per call; `attach` renders the whole group once.
    pub fn add_completed(&mut self, args: &Value, result: String) {
        let command = clean(args["command"].as_str().unwrap_or(""));
        let call_kind = kind(&command);
        let timeout = args["timeout_s"].as_f64().or_else(|| args["timeout_s"].as_str()?.parse().ok());
        self.calls.lock().unwrap().push(Call { command, kind: call_kind, result: Some(result), timeout, output: None });
    }

    pub fn attach(&mut self, log: &ScreenLog) {
        if self.index.is_some() {
            return;
        }
        let calls = self.calls.clone();
        self.index = Some(log.print(
            false,
            Box::new(move |width, expanded| {
                let calls = calls.lock().unwrap_or_else(|e| e.into_inner());
                Renderer::draw_lines(&render(&calls, width, expanded), Some(rich::ColorSystem::TrueColor))
            }),
        ));
    }

    pub fn running(&self) -> bool {
        self.calls.lock().unwrap().last().is_some_and(|c| c.result.is_none())
    }

    /// A pipe cannot revise earlier output, so print the completed group once, without screen marks.
    pub fn plain(&self, width: usize) -> Vec<Line> {
        let mut rows = render(&self.calls.lock().unwrap(), width, false);
        for seg in rows.iter_mut().flatten() {
            seg.text = crate::tui::strip_marks(&seg.text);
        }
        rows
    }

    pub fn end(&self, log: Option<&ScreenLog>, result: Option<&str>) {
        {
            let mut calls = self.calls.lock().unwrap();
            let Some(c) = calls.iter_mut().find(|c| c.result.is_none()) else { return };
            c.result = Some(result.unwrap_or(STOPPED).into());
            c.output = None;
        }
        if let (Some(log), Some(index)) = (log, self.index) {
            log.follow(index, None);
            log.update(index);
        }
    }
}

const KINDS: [(&str, &str, &str, &str); 4] = [
    ("Searching for", "Searched for", "pattern", "patterns"),
    ("Reading", "Read", "file", "files"),
    ("Listing", "Listed", "directory", "directories"),
    ("Running", "Ran", "shell command", "shell commands"),
];

/// Only for display. A command which writes a file is not described as merely reading it.
fn kind(command: &str) -> usize {
    static WRITES: OnceLock<Regex> = OnceLock::new();
    static REDIRECT: OnceLock<Regex> = OnceLock::new();
    let writes = WRITES.get_or_init(|| Regex::new(r"\btee\b|\bsed\s+(?:-\w+\s+)*-i|\s-(?:delete|exec)\b").unwrap());
    let redirect = REDIRECT.get_or_init(|| Regex::new(r"(?:^|[^0-9&])>>?\s*(\S+)").unwrap());
    if writes.is_match(command)
        || redirect.captures_iter(command).any(|c| &c[1] != "/dev/null" && !c[1].starts_with('&'))
    {
        return 3;
    }
    for part in command.split(['&', '|', ';', '\n']) {
        let mut words = part.split_whitespace();
        let Some(first) = words.next() else { continue };
        return match first {
            "cd" | "export" | "set" | "source" | "." | "pushd" | "popd" => continue,
            "git" if words.next() == Some("grep") => 0,
            "grep" | "rg" | "ag" | "ack" | "find" | "fd" => 0,
            "cat" | "head" | "tail" | "less" | "more" | "nl" | "wc" | "bat" => 1,
            "ls" | "tree" | "du" | "exa" | "eza" => 2,
            _ => 3,
        };
    }
    3
}

fn summary(calls: &[Call], active: bool) -> Line {
    let mut counts = [0; 4];
    for c in calls {
        counts[c.kind] += 1;
    }
    let mut line = vec![];
    for (i, n) in counts.into_iter().enumerate().filter(|(_, n)| *n > 0) {
        let (present, past, one, many) = KINDS[i];
        let verb = if active { present } else { past };
        let verb = if line.is_empty() { verb.into() } else { format!(", {}", verb.to_lowercase()) };
        line.push(seg(format!("{verb} "), ""));
        line.push(seg(n.to_string(), "bold"));
        line.push(seg(format!(" {}", if n == 1 { one } else { many }), ""));
    }
    if active {
        line.push(seg("…", ""));
    } else {
        for s in &mut line {
            s.style = rich::under("dim", &s.style);
        }
    }
    line
}

pub(super) fn parts(result: &str) -> (&str, bool, String) {
    let (body, tail) = result.rsplit_once('\n').unwrap_or(("", result));
    if !tail.starts_with('[') {
        return (result, false, "not run".into());
    }
    let ok = tail.starts_with("[exit 0");
    let status = tail.trim_matches(['[', ']']).split(", ").skip(usize::from(ok)).collect::<Vec<_>>().join(" · ");
    (body, ok, clean(&status))
}

pub(super) fn headless(name: &str, args: &Value, width: usize) -> Line {
    if name != "bash" {
        let shown = clean(&crate::pyjson::to_string(args, crate::pyjson::UNICODE));
        let room = width.min(110).saturating_sub(7 + rich::cell_len(name)).max(12);
        return vec![seg(BRANCH, "rule"), seg(clean(name), "bold"), seg(format!("({})", fit(&shown, room)), "")];
    }
    let command = clean(args["command"].as_str().unwrap_or(""));
    let timeout = args["timeout_s"].as_f64().or_else(|| args["timeout_s"].as_str()?.parse().ok());
    let mut row = vec![seg(BRANCH, "rule"), seg("$ ", "shell")];
    let room = width.min(110).saturating_sub(rich::line_len(&row) + 1);
    row.extend(command_parts(&command, timeout, room));
    row
}

fn command_parts(command: &str, timeout: Option<f64>, room: usize) -> Line {
    let mut words = crate::util::splitlines(command.trim());
    let first = words.next().unwrap_or_default();
    let more = words.count();
    let mut notes = match more {
        0 => String::new(),
        1 => " +1 line".into(),
        n => format!(" +{n} lines"),
    };
    if let Some(t) = timeout.filter(|&t| t > 0.0) {
        notes += &format!(" · timeout {}", duration(t));
    }
    let mut row = vec![seg(fit(first, room.saturating_sub(rich::cell_len(&notes)).max(12)), "")];
    if !notes.is_empty() {
        row.push(seg(notes, "dim"));
    }
    row
}

fn header(c: &Call, width: usize, lead: &str, status: &str, style: &str) -> Line {
    let edge = width.min(110).saturating_sub(1);
    let used = rich::cell_len(lead) + rich::cell_len(status) + 4;
    let mut row = vec![seg(lead, "rule"), seg("\u{2064}$ ", "shell")];
    row.extend(command_parts(&c.command, c.timeout, edge.saturating_sub(used)));
    let spaces = edge.saturating_sub(rich::line_len(&row) + rich::cell_len(status)).max(2);
    row.push(seg(" ".repeat(spaces), ""));
    row.push(seg(status, style));
    row
}

fn lines(out: &mut Vec<Line>, lead: &str, text: Line, width: usize) {
    let (mark, rest) = leads(vec![seg(lead, "rule")], Some(vec![seg(format!("{PIPE}  "), "rule")]), true);
    out.extend(gutter(width, &mark, Some(&rest), |w| rich::wrap_for(&text, w, 8, true)));
}

fn detail(out: &mut Vec<Line>, c: &Call, width: usize) {
    let running;
    let (body, status, style) = if let Some(result) = &c.result {
        let (body, ok, status) = parts(result);
        (body, status, if ok { "dim" } else { "err" })
    } else {
        // The file holds the command first. Limit the read as well as the number of displayed lines.
        use std::io::Read;
        let mut bytes = vec![];
        if let Some(file) = c.output.as_ref().and_then(|path| std::fs::File::open(path).ok()) {
            let _ = file.take(2_000_000).read_to_end(&mut bytes);
        }
        running = String::from_utf8_lossy(&bytes).into_owned();
        let text = running.strip_prefix("$ ").and_then(|s| s.split_once('\n')).map_or(&*running, |p| p.1);
        (text, "running".into(), "accent")
    };
    out.push(header(c, width, BRANCH, &status, style));
    for part in c.command.trim().lines().skip(1) {
        let text = rich::expand_tabs_str(part, 4);
        out.push(vec![
            seg(" │  \u{2064}", "rule"),
            seg(fit(&format!("  {text}"), width.saturating_sub(5).max(20)), ""),
        ]);
    }
    if c.result.is_none() && body.trim().is_empty() {
        return;
    }
    let mut rows = Vec::new();
    let mut n = 0usize;
    for line in crate::util::splitlines(body.trim_end_matches('\n')) {
        if n < 500 {
            rows.push(clean(line));
        }
        n += 1;
    }
    if n > 500 {
        rows.push(format!("… +{} lines", n - 500));
    } else if rows.is_empty() {
        rows.push("(no output)".into());
    }
    for text in rows {
        out.push(vec![seg(" │    \u{2064}", "rule"), seg(fit(&text, width.saturating_sub(7).max(20)), "dim")]);
    }
}

fn render(calls: &[Call], width: usize, expanded: bool) -> Vec<Line> {
    let mut out = vec![];
    if expanded {
        for (i, c) in calls.iter().enumerate() {
            if i != 0 {
                out.push(vec![seg(PIPE, "rule")]);
            }
            detail(&mut out, c, width);
        }
        return out;
    }
    let failed: Vec<_> = calls
        .iter()
        .filter_map(|c| {
            let result = c.result.as_deref().filter(|&s| s != STOPPED)?;
            let (body, ok, status) = parts(result);
            (!ok).then_some((c, body, status))
        })
        .collect();
    let mut line = summary(calls, calls.last().is_some_and(|c| c.result.is_none()));
    if !failed.is_empty() {
        line.push(seg(format!(" · {} failed", failed.len()), "err"));
    }
    if calls.iter().any(|c| c.result.as_deref() == Some(STOPPED)) {
        line.push(seg(" · stopped", "dim"));
    }
    lines(&mut out, BRANCH, line, width);
    for &(c, body, ref status) in failed.iter().take(3) {
        out.push(header(c, width, INDENT, status, "err"));
        let mut ring = std::collections::VecDeque::with_capacity(8);
        let mut total = 0usize;
        for line in crate::util::splitlines(body.trim_end_matches('\n')) {
            if ring.len() == 8 {
                ring.pop_front();
            }
            ring.push_back(line);
            total += 1;
        }
        let mut tail = Vec::with_capacity(8);
        if total > 8 {
            let hint = if width >= 56 { " (ctrl+o for all of it)" } else { " (ctrl+o)" };
            tail.push(format!("… +{} earlier lines{hint}", total - 7));
            ring.pop_front();
        }
        tail.extend(ring.into_iter().map(clean));
        for text in tail {
            out.push(vec![seg(" │      \u{2064}", "rule"), seg(fit(&text, width.saturating_sub(9).max(20)), "dim")]);
        }
    }
    if failed.len() > 3 {
        let text = format!("… and {} more failed (ctrl+o for every command)", failed.len() - 3);
        let lead = [seg(" │    \u{2064}", "rule")];
        out.extend(gutter(width, &lead, Some(&lead), |w| rich::wrap_for(&[seg(&text, "dim")], w, 8, true)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plain(rows: Vec<Line>) -> Vec<String> {
        rows.iter().map(|l| crate::tui::strip_marks(&rich::plain(l))).collect()
    }

    #[test]
    fn calls_are_summarized_by_kind_in_the_same_order_as_python() {
        for (cmd, expected) in [
            ("cd a && git grep hello", 0),
            ("export A=a; cat /tmp/input | head", 1),
            ("ls -l 2>/dev/null", 2),
            ("cat > file", 3),
            ("rg pattern | tee log", 3),
            ("find . -delete", 3),
            ("cat file >/dev/null", 1),
        ] {
            assert_eq!(kind(cmd), expected, "{cmd}");
        }
        let calls = ["make", "rg a", "cat f", "ls", "cat g"].map(|cmd| Call {
            command: cmd.into(),
            kind: kind(cmd),
            timeout: None,
            result: None,
            output: None,
        });
        assert_eq!(
            rich::plain(&summary(&calls, true)),
            "Searching for 1 pattern, reading 2 files, listing 1 directory, running 1 shell command…"
        );
        assert_eq!(
            rich::plain(&summary(&calls, false)),
            "Searched for 1 pattern, read 2 files, listed 1 directory, ran 1 shell command"
        );
    }

    #[test]
    fn fold_keeps_the_tail_of_failures_and_limits_their_number() {
        let mut out: String = (0..30).map(|n| format!("step {n}\n")).collect();
        out.push_str("error: linker failed\n[exit 2, 3.0s]");
        let calls = (0..5)
            .map(|n| {
                let command = format!("make target{n}");
                let call_kind = kind(&command);
                Call {
                    command,
                    kind: call_kind,
                    timeout: None,
                    output: None,
                    result: Some(if n == 0 {
                        out.clone()
                    } else if n < 4 {
                        "\n[exit 2, 3.0s]".into()
                    } else {
                        "fine\n[exit 0, 0.1s]".into()
                    }),
                }
            })
            .collect::<Vec<_>>();
        let rows = plain(render(&calls, 100, false));
        assert_eq!(rows[0], " ├─ Ran 5 shell commands · 4 failed");
        assert!(rows[1].starts_with(" │    $ make target0") && rows[1].ends_with("exit 2 · 3.0s"));
        assert_eq!(rows[2], " │      … +24 earlier lines (ctrl+o for all of it)");
        assert_eq!(rows[3], " │      step 24");
        assert_eq!(rows[9], " │      error: linker failed");
        assert_eq!(rows[12], " │    … and 1 more failed (ctrl+o for every command)");
        assert_eq!(rows.len(), 13);
        let narrow = plain(render(&calls, 44, false));
        assert!(narrow.iter().all(|s| rich::cell_len(s) <= 44));
        assert!(plain(render(&calls, 100, true)).join("\n").contains("fine"));
    }

    #[test]
    fn an_aside_and_an_interruption_finish_the_original_group() {
        let log = Arc::new(ScreenLog::default());
        let mut r = Renderer::screen(log.clone());
        r.user("try it", &[]);
        r.observe("tool_start", &json!({"name":"bash","args":{"command":"sleep 10"}}));
        r.command("/status");
        r.info("15 tokens", "");
        r.interrupted();
        let text = clean(&log.view(100).join("\n"));
        assert!(text.contains("Ran 1 shell command · stopped"), "{text}");
        assert!(!text.contains("Running"));
        assert_eq!(text.matches("15 tokens").count(), 1);
        log.toggle_commands();
        assert!(clean(&log.view(100).join("\n")).contains("stopped"));
    }

    #[test]
    fn retry_removes_only_the_failed_attempt_and_keeps_an_aside() {
        let log = Arc::new(ScreenLog::default());
        let mut r = Renderer::screen(log.clone());
        r.user("question", &[]);
        r.observe("model_call", &json!({}));
        let delta = json!({"event":"response.output_text.delta", "data":{"delta":"repeated\n\n"}});
        r.observe("stream", &delta);
        r.command("/usage");
        r.info("current usage", "");
        r.observe("retry", &json!({"wait_s":1}));
        r.observe("stream", &delta);
        r.end_turn("replied", "repeated", 0.1);
        let text = clean(&log.view(100).join("\n"));
        assert_eq!(text.matches("repeated").count(), 1, "{text}");
        assert_eq!(r.stream_chars, 10);
        assert_eq!(text.matches("current usage").count(), 1);
    }
}
