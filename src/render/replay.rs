//! Feed a recorded turn through the same Markdown layout and command groups as a live one.
use super::{compaction_note, duration, footer, seg, Agent, Renderer, PIPE};
use crate::export::OutputReader;
use crate::questions;
use crate::util::{s, truthy};
use serde_json::{json, Value};
use std::path::Path;

const REPLAY_STEPS: usize = 40;

/// The entries of a session's timeline that the terminal shows.
pub(crate) fn replayed(timeline: Vec<Value>) -> Vec<Value> {
    timeline.into_iter().filter(|e| !matches!(s(e, "kind"), "step" | "shared" | "refusal")).collect()
}

impl Renderer {
    /// Return the number of entries hidden until the first Ctrl+O.
    pub fn replay(&mut self, agent: &Agent, entries: &[Value], resumed: bool, every: bool) -> usize {
        let mut hidden = if every { 0 } else { entries.len().saturating_sub(REPLAY_STEPS) };
        if hidden > 0 {
            self.notice(&format!("… {hidden} earlier steps · ctrl+o shows them (/export the whole session)"), "dim");
            while hidden < entries.len() && entries[hidden]["kind"] != "user" {
                hidden += 1
            }
        }
        self.replay_entries(&agent.h, &entries[hidden..]);
        if resumed {
            let foot = footer(agent);
            let mut text = format!("Resumed · {} model calls so far · {}", agent.meta["turn"], foot.model);
            if let Some(share) = foot.level.filter(|v| *v > 0.0) {
                text += &format!(" · {:.0}% context", share * 100.0);
            }
            if !foot.tail.is_empty() {
                text += &format!(" · {}", foot.tail)
            }
            self.notice(&text, "dim");
        }
        hidden
    }

    /// The turns of *entries*, below what is already there.
    pub(crate) fn replay_entries(&mut self, dir: &Path, entries: &[Value]) {
        let outputs = OutputReader::new(dir);
        let (mut started, mut last) = (None, None);
        for e in entries {
            if e["kind"] == "user" && !truthy(e.get("queued")) {
                self.receipt(started, last);
                started = e["ts"].as_f64();
            }
            self.replay_one(&outputs, e);
            last = e["ts"].as_f64().or_else(|| e["result"]["ts"].as_f64()).or(last);
        }
        self.receipt(started, last);
        self.end_group();
        self.attempt.clear();
    }

    fn receipt(&mut self, started: Option<f64>, last: Option<f64>) {
        if self.in_turn {
            let took = match (started, last) {
                (Some(start), Some(end)) if end >= start && start > 0.0 => {
                    format!("Worked for {}", duration(end - start))
                }
                _ => "Done".to_string(),
            };
            self.close_turn(vec![seg("✓ ", "ok"), seg(took, "dim")]);
        }
    }

    fn replay_one(&mut self, outputs: &OutputReader, e: &Value) {
        match s(e, "kind") {
            "user" => {
                let n = e["images"].as_u64().unwrap_or(0);
                let labels = if n > 0 { vec![format!("{n} image{}", if n == 1 { "" } else { "s" })] } else { vec![] };
                self.user(s(e, "text"), &labels);
            }
            "assistant" | "finish" => {
                self.close_line();
                self.in_reply = false;
                if e["kind"] == "assistant" {
                    self.write(s(e, "text"));
                    self.close_line();
                } else if !s(e, "summary").trim().is_empty() {
                    self.reply(s(e, "summary"));
                }
                if truthy(e.get("partial")) {
                    let mark = vec![seg(format!("{PIPE}  "), "rule")];
                    let note = "… the rest of this reply was not kept in the log (sessions before this version \
                              cut long replies)";
                    self.block(mark.clone(), Some(mark), vec![seg(note, "dim")], false);
                }
            }
            "edit" => {
                let mut data = e.clone();
                data["when"] = json!(if truthy(e.get("you")) { "between turns" } else { "" });
                self.observe("transcript_edit", &data);
            }
            "compaction" | "compaction_failed" => {
                self.notice(&compaction_note(e), if truthy(e.get("error")) { "warn" } else { "dim" });
            }
            "interrupt" => self.interrupted(),
            "turn_end" if !matches!(s(e, "status"), "" | "replied" | "done") => {
                let line = format!("{}: {}", s(e, "status"), s(e, "summary"));
                self.close_turn(vec![seg(super::clean(line.trim_end_matches([':', ' '])), "err")]);
            }
            "bash"
                if e["args"].get("_truncated").is_none() && (e["result"].is_object() || truthy(e.get("stopped"))) =>
            {
                let r = &e["result"];
                let tail = if r.is_null() {
                    "[stopped]".to_owned()
                } else if truthy(r.get("killed")) {
                    format!("[killed after {}s timeout]", r["duration_s"])
                } else {
                    format!("[exit {}, {:.1}s]", r["exit_code"], r["duration_s"].as_f64().unwrap_or(0.0))
                };
                let body = outputs.bash_output_clipped(e, 131_072);
                let result = format!("{}\n{tail}", body.trim_end_matches('\n'));
                if self.live {
                    self.settle();
                    self.close_line();
                    if self.group.is_none() {
                        self.gap("tool");
                    }
                    self.group.get_or_insert_with(Default::default).add_completed(&e["args"], result);
                } else {
                    let mut data = json!({"name":"bash","args":e["args"]});
                    self.observe("tool_start", &data);
                    data["result"] = json!(result);
                    self.observe("tool_end", &data);
                }
            }
            questions::TOOL if e["result"].is_object() => {
                let result = &e["result"]["result"];
                self.observe("tool_end", &json!({"name":questions::TOOL,"args":e["args"],"result":result}));
            }
            kind @ ("bash" | "apply_patch" | "view_image") => {
                let args = &e["args"];
                let cmd = args["_truncated"].as_str().unwrap_or_else(|| s(args, "command"));
                let mark = vec![seg(super::BRANCH, "rule")];
                let ok = e["result"].is_object() && e["result"]["ok"] != false && kind != "bash";
                let mut text = vec![seg(super::clean(if cmd.is_empty() { kind } else { cmd }), "")];
                if !ok {
                    text.push(seg(" · failed", "err"))
                }
                self.gap("tool");
                self.block(mark, None, text, false);
            }
            _ => {}
        }
    }
}
