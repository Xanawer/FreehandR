//! The status command needs just a snapshot of the counters, including while the worker owns the session.
use super::{clean, cost_of, plan_of, rich, seg, Renderer};
use crate::runtime::{agent, auth, auth::method::Method, providers};
use crate::services::keyed_services;
use crate::util::{self, commas, truthy};
use crate::{session, tui};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::Path;

type Object = Map<String, Value>;

fn get<'a>(data: &'a Object, k: &str) -> &'a str {
    data.get(k).and_then(Value::as_str).unwrap_or("")
}

fn count(data: &Object, k: &str) -> u64 {
    data.get(k).and_then(Value::as_u64).unwrap_or(0)
}

fn credentials(cfg: &Object, meta: &Object) -> Vec<String> {
    let mut found = vec![];
    let store = auth::Store::new(None);
    let plan = get(meta, "auth") == "chatgpt" || agent::plan_signs(cfg);
    if let Some(acct) = store.active().filter(|a| truthy(a.get("refresh_token"))) {
        let who = if get(&acct, "email").is_empty() { get(&acct, "subject") } else { get(&acct, "email") };
        let usage = if truthy(acct.get("plan_usage")) { "" } else { ", plan usage not enabled" };
        let used = if plan { " (in use)" } else { "" };
        found.push(format!("ChatGPT sign-in ({who}){usage}{used}"));
    }
    if crate::runtime::copilot::ready() {
        found.push("GitHub Copilot (official runtime)".into());
    }
    if crate::runtime::cliproxy::active(cfg) {
        if let Ok((_, source)) = crate::runtime::cliproxy::credential() {
            found.push(format!("CLIProxy {source} (in use)"));
        }
    }
    if let Some(signed) = Method::of(cfg).ok().and_then(|m| m.external_label(cfg)) {
        found.push(format!("{signed} (in use)"));
    }
    let saved = store.api_keys();
    let key = matches!(Method::of(cfg), Ok(Method::Key { .. })) && !plan;
    let names: BTreeSet<_> = keyed_services().map(|(_, env)| env).chain(saved.keys().map(String::as_str)).collect();
    for name in names {
        let used = if get(cfg, "api_key_env") == name && key { " (in use)" } else { "" };
        if std::env::var_os(name).is_some_and(|s| !s.is_empty()) {
            found.push(format!("{name} in the environment{used}"));
        } else if saved.contains_key(name) {
            found.push(format!("{name} saved{used}"));
        }
    }
    found
}

fn tokens(meta: &Object) -> String {
    let input = count(meta, "input_tokens");
    let cached = if input > 0 {
        format!(" ({:.0}% cached)", 100.0 * count(meta, "cached_tokens") as f64 / input as f64)
    } else {
        String::new()
    };
    let mut text = format!("in {}{cached} · out {}", commas(input), commas(count(meta, "output_tokens")));
    let cost = cost_of(meta, false);
    if !cost.is_empty() {
        text += &format!(" · {cost}")
    }
    text
}

impl Renderer {
    pub fn usage(&mut self, meta: &Object) {
        let calls = count(meta, "model_calls");
        let suffix = if calls == 1 { "" } else { "s" };
        self.info(&format!("This session: {calls} model call{suffix} · {}", tokens(meta)), "");
        if get(meta, "auth") == "chatgpt" {
            self.info(&format!("Your ChatGPT plan's usage: {}", auth::USAGE_URL), "dim");
        }
    }

    pub fn status(&mut self, cfg: &Object, meta: &Object, cwd: &Path, dir: &Path) {
        let cred = credentials(cfg, meta);
        let provider = match get(cfg, "provider") {
            "" => providers::RESPONSES,
            name => name,
        };
        let model = format!("{} · {} · {provider}", get(cfg, "model"), get(cfg, "reasoning_effort"));
        let calls = format!(
            "model calls {} · tool calls {} · context edits {}",
            count(meta, "model_calls"),
            count(meta, "tool_calls"),
            count(meta, "transcript_edits")
        );
        let used = count(meta, "last_context_tokens");
        let window = count(cfg, "context_window");
        let mut context = format!("{} tokens", commas(used));
        if window > 0 {
            context += &format!(" of {} ({:.0}%)", commas(window), 100.0 * used as f64 / window as f64);
        }
        let settings = session::load_settings();
        let servers = crate::mcp::servers(&settings).len();
        let skills = session::skills(cwd, cfg.get("project_instructions") != Some(&Value::Bool(false))).len();
        let suffix = |n| if n == 1 { "" } else { "s" };
        let extras =
            format!("{servers} MCP server{} (/mcp) · {skills} skill{} (/skills)", suffix(servers), suffix(skills));
        let location = tui::short_place(&dir.to_string_lossy(), util::home_dir().to_str(), 0);
        self.grid(vec![
            ("Model", model),
            ("Account", plan_of(cfg, meta)),
            ("Credentials", if cred.is_empty() { "none: /login".into() } else { cred.join(" · ") }),
            ("Context", context),
            ("This session", calls),
            ("Tokens", tokens(meta)),
            ("Extras", extras),
            ("Session", location),
        ]);
    }

    fn grid(&mut self, rows: Vec<(&'static str, String)>) {
        self.close_line();
        self.in_reply = false;
        self.printed = true;
        let lead = self.lead();
        let column = rows.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
        self.layout(false, move |width, _| {
            let mut lines = vec![];
            let room = width.saturating_sub(rich::line_len(&lead) + column + 3).max(1);
            for (label, data) in &rows {
                let style = if data == "none: /login" { "warn" } else { "" };
                let value = clean(data);
                let value = if *label == "Session" { tui::fit(&value, room) } else { value };
                for (i, line) in rich::wrap_tabs(&[seg(value, style)], room, 8).into_iter().enumerate() {
                    let mut row = lead.clone();
                    let key = if i == 0 { *label } else { "" };
                    row.push(seg(format!("{key:<column$}   "), "dim"));
                    row.extend(line);
                    lines.push(rich::truncate(row, width));
                }
            }
            lines
        });
    }
}

impl Renderer {
    /// Rebuild the two-column command list and the keyboard columns when the terminal changes width.
    pub fn help(&mut self, commands: &'static [(&'static str, &'static str)]) {
        let mut entries = vec![];
        for &(cmd, about) in commands {
            let title = match cmd {
                "/diff" => Some("Conversation"),
                "/new" => Some("Session"),
                "/model" => Some("Model"),
                "/login" => Some("Setup"),
                _ => None,
            };
            if let Some(title) = title {
                if !entries.is_empty() {
                    entries.push((String::new(), String::new()));
                }
                entries.push((title.to_string(), String::new()));
            }
            entries.push((format!("  {cmd}"), about.to_string()));
        }
        self.directory(entries, true);
    }

    pub fn skills(&mut self, cwd: &Path, trusted: bool) {
        let found = session::skills(cwd, trusted);
        if found.is_empty() {
            self.info("No skills: `freehand skills` says where they go.", "dim");
            return;
        }
        self.directory(found.into_iter().map(|s| (clean(&s.name), clean(&s.description))).collect(), false);
    }

    pub fn tool_directory(&mut self, entries: Vec<(String, String)>) {
        let lead = self.lead();
        let widest = entries.iter().map(|(k, _)| rich::cell_len(k)).max().unwrap_or(0);
        self.layout(false, move |width, _| {
            let room = width.saturating_sub(rich::line_len(&lead));
            let first = widest.min(room);
            entries
                .iter()
                .map(|(name, description)| {
                    let mut row = lead.clone();
                    let key = tui::fit(name, first);
                    row.push(seg(&key, "accent"));
                    row.push(seg(" ".repeat((first + 2).saturating_sub(rich::cell_len(&key))), ""));
                    row.push(seg(tui::fit(description, room.saturating_sub(first + 2)), "dim"));
                    rich::truncate(row, width)
                })
                .collect()
        });
    }

    fn directory(&mut self, entries: Vec<(String, String)>, keys: bool) {
        self.close_line();
        self.in_reply = false;
        self.printed = true;
        let lead = self.lead();
        let widest = entries.iter().map(|(k, _)| rich::cell_len(k)).max().unwrap_or(0);
        self.layout(false, move |width, _| {
            let room = width.saturating_sub(rich::line_len(&lead)).max(1);
            let col = widest.min(room.saturating_sub(4));
            let mut lines = vec![];
            for (name, about) in &entries {
                if keys && about.is_empty() {
                    let mut row = lead.clone();
                    row.push(seg(name, "title"));
                    lines.push(rich::truncate(row, width));
                    continue;
                }
                let label = tui::fit(name, col);
                let descriptions = rich::wrap_tabs(&[seg(about, "dim")], room.saturating_sub(col + 2).max(1), 8);
                for (i, line) in descriptions.into_iter().enumerate() {
                    let mut row = lead.clone();
                    let key = if i == 0 { label.as_str() } else { "" };
                    row.push(seg(key, "accent"));
                    row.push(seg(" ".repeat((col + 2).saturating_sub(rich::cell_len(key))), ""));
                    row.extend(line);
                    lines.push(rich::truncate(row, width));
                }
            }
            if keys {
                lines.push(lead.clone());
                let mut heading = lead.clone();
                heading.push(seg("Keys", "title"));
                lines.push(rich::truncate(heading, width));
                let mut all = tui::SHORTCUTS.to_vec();
                all.extend([("\\ enter", "new line"), ("?", "these keys")]);
                let kw = all.iter().map(|(k, _)| rich::cell_len(k)).max().unwrap_or(0);
                let ww = all.iter().map(|(_, w)| rich::cell_len(w)).max().unwrap_or(0);
                let cols = (width.saturating_sub(2) / (kw + ww + 4)).clamp(1, 3);
                let rows = all.len().div_ceil(cols);
                for r in 0..rows {
                    let mut row = lead.clone();
                    for c in 0..cols {
                        let Some(&(key, what)) = all.get(c * rows + r) else { break };
                        row.push(seg("  ", ""));
                        row.push(seg(format!("{key:<kw$}"), "accent"));
                        row.push(seg(format!("  {what:<ww$}"), "dim"));
                    }
                    lines.push(rich::truncate(row, width));
                }
            }
            lines
        });
    }
}
