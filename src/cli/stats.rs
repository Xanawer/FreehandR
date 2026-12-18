//! Usage in local sessions and the two external log formats. Only accumulate counters and model
//! names. Rollout counts are cumulative, while Claude may repeat a message in several records.
use super::*;
use crate::runtime::pricing;
use crate::util::s;
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::BufReader,
    time::UNIX_EPOCH,
};

#[derive(Default)]
struct Totals {
    sessions: HashSet<String>,
    calls: u64,
    input: u64,
    cached: u64,
    output: u64,
    cost: f64,
    unpriced: u64,
}

#[derive(Default)]
struct Usage {
    calls: u64,
    input: u64,
    cached: u64,
    written: u64,
    output: u64,
    cost: Option<f64>,
}

impl Usage {
    fn estimate_with(&self, rates: Option<[f64; 4]>) -> Option<f64> {
        let [input, cached, write, output] = rates?;
        let plain = self.input.saturating_sub(self.cached).saturating_sub(self.written);
        Some(
            plain as f64 * input
                + self.cached as f64 * cached
                + self.written as f64 * write
                + self.output as f64 * output,
        )
    }
}

fn resolve_rates(model: &str) -> Option<[f64; 4]> {
    let price = pricing::lookup(model)
        .or_else(|| pricing::lookup(&pricing::base_model(model)))
        .cloned()
        .or_else(|| pricing::cached_pricing(model))?;
    let input = price["input"].as_f64()?;
    let cached = price["cached_input"].as_f64()?;
    let write = price["cache_write"].as_f64().unwrap_or(input);
    let output = price["output"].as_f64()?;
    Some([input, cached, write, output])
}

#[derive(Default)]
struct Groups {
    by_model: bool,
    rows: Vec<(String, Totals)>,
    rates: HashMap<String, Option<[f64; 4]>>,
}
impl Groups {
    fn model_rates(&mut self, model: &str) -> Option<[f64; 4]> {
        if let Some(&cached) = self.rates.get(model) {
            return cached;
        }
        let found = resolve_rates(model);
        self.rates.insert(model.to_owned(), found);
        found
    }

    fn add(&mut self, tool: &str, model: &str, id: &str, u: Usage) {
        let cost = u.cost.or_else(|| u.estimate_with(self.model_rates(model)));
        let name = if self.by_model { format!("{tool} · {}", util::clean(model)) } else { tool.to_owned() };
        let i = self.rows.iter().position(|(k, _)| *k == name).unwrap_or_else(|| {
            self.rows.push((name, Totals::default()));
            self.rows.len() - 1
        });
        let t = &mut self.rows[i].1;
        t.sessions.insert(id.into());
        t.calls = t.calls.saturating_add(u.calls);
        t.input = t.input.saturating_add(u.input);
        t.cached = t.cached.saturating_add(u.cached);
        t.output = t.output.saturating_add(u.output);
        if let Some(cost) = cost {
            t.cost += cost;
        } else {
            t.unpriced = t.unpriced.saturating_add(u.input);
        }
    }

    fn freehand(&mut self, since: f64) {
        for info in session::all_sessions().into_iter().filter(|i| i.updated >= since) {
            let cfg = util::read_json(&info.path.join("config.json")).unwrap_or_default();
            let model = cfg["model"].as_str().unwrap_or("None");
            let n = |k: &str| info.meta.get(k).and_then(Value::as_u64).unwrap_or_default();
            let cost = (info.meta.get("cost_known") != Some(&Value::Bool(false)))
                .then(|| info.meta.get("cost_usd").and_then(Value::as_f64).unwrap_or_default());
            self.add(
                "Freehand",
                model,
                &info.id(),
                Usage {
                    calls: n("model_calls"),
                    input: n("input_tokens"),
                    cached: n("cached_tokens"),
                    written: n("cache_write_tokens"),
                    output: n("output_tokens"),
                    cost,
                },
            );
        }
    }

    fn codex(&mut self, path: &Path, id: &str) {
        let (mut calls, mut model, mut total) = (0, "None".to_owned(), Value::Null);
        scan_jsonl(path, |raw| {
            if !has_bytes(raw, b"turn_context") && !has_bytes(raw, b"token_count") {
                return;
            }
            let Ok(event) = serde_json::from_slice::<Value>(raw) else { return };
            let payload = &event["payload"];
            if event["type"] == "turn_context" && !s(payload, "model").is_empty() {
                model = s(payload, "model").to_string();
            } else if event["type"] == "event_msg"
                && payload["type"] == "token_count"
                && util::truthy(payload.get("info"))
            {
                calls += 1;
                if util::truthy(payload["info"].get("total_token_usage")) {
                    total = payload["info"]["total_token_usage"].clone();
                }
            }
        });
        if total.is_object() {
            let n = |k: &str| total[k].as_u64().unwrap_or_default();
            self.add(
                "Codex",
                &model,
                id,
                Usage {
                    calls,
                    input: n("input_tokens"),
                    cached: n("cached_input_tokens"),
                    written: n("cache_write_input_tokens"),
                    output: n("output_tokens"),
                    cost: None,
                },
            );
        }
    }

    fn claude(&mut self, path: &Path, id: &str) {
        let mut seen = HashSet::new();
        scan_jsonl(path, |raw| {
            if !has_bytes(raw, b"\"assistant\"") || !has_bytes(raw, b"\"usage\"") {
                return;
            }
            let Ok(event) = serde_json::from_slice::<Value>(raw) else { return };
            if event["type"] != "assistant" {
                return;
            }
            let msg = &event["message"];
            if !util::truthy(msg.get("usage")) {
                return;
            }
            let key = (msg["id"].clone(), event["requestId"].clone());
            if !seen.insert(key) {
                return;
            }
            let n = |k: &str| msg["usage"][k].as_u64().unwrap_or_default();
            let cached = n("cache_read_input_tokens");
            let written = n("cache_creation_input_tokens");
            let input = n("input_tokens").saturating_add(cached).saturating_add(written);
            self.add(
                "Claude Code",
                msg["model"].as_str().unwrap_or("None"),
                id,
                Usage { calls: 1, input, cached, written, output: n("output_tokens"), cost: None },
            );
        });
    }

    fn external(&mut self, root: PathBuf, codex: bool, since: f64) {
        let mut dirs = vec![(root, 0)];
        while let Some((dir, depth)) = dirs.pop() {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                let Ok(meta) = path.symlink_metadata() else { continue };
                if meta.is_dir() && (codex || depth == 0) {
                    dirs.push((path, depth + 1));
                    continue;
                }
                if !meta.is_file() || path.extension().is_none_or(|ext| ext != "jsonl") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|v| v.to_str()) else { continue };
                let time = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default();
                if time.as_secs_f64() < since {
                    continue;
                }
                if codex && stem.starts_with("rollout-") {
                    self.codex(&path, stem);
                } else if !codex && depth == 1 {
                    self.claude(&path, stem);
                }
            }
        }
    }
}

fn has_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else { return true };
    if haystack.len() < needle.len() {
        return false;
    }
    let end = haystack.len() - needle.len();
    let mut i = 0;
    while i <= end {
        if let Some(pos) = haystack[i..=end].iter().position(|&b| b == first) {
            let at = i + pos;
            if &haystack[at + 1..at + needle.len()] == rest {
                return true;
            }
            i = at + 1;
        } else {
            break;
        }
    }
    false
}

fn scan_jsonl(path: &Path, mut on_line: impl FnMut(&[u8])) {
    let Ok(file) = fs::File::open(path) else { return };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf = Vec::with_capacity(4096);
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => on_line(&buf),
        }
    }
}

fn dollars(value: f64) -> String {
    let text = format!("{value:.2}");
    if let Some((whole, part)) = text.split_once('.') {
        if let Ok(n) = whole.parse::<u64>() {
            return format!("${}.{}", util::commas(n), part);
        }
    }
    format!("${text}")
}

pub(super) fn report(days: f64, by_model: bool) -> i32 {
    let since = util::now() - days * 86400.;
    let mut groups = Groups { by_model, ..Default::default() };
    groups.freehand(since);
    groups.external(util::home_dir().join(".codex/sessions"), true, since);
    groups.external(util::home_dir().join(".claude/projects"), false, since);
    let mut rows = groups.rows;
    rows.sort_by_key(|(_, t)| std::cmp::Reverse(t.input));
    println!("Token use in the last {days} days (Freehand sessions; Codex and Claude Code from their local logs)");
    let width = rows.iter().map(|(k, _)| k.chars().count()).max().unwrap_or(0).max(8);
    println!("{:width$}  sessions   calls     input  cached    output  est. cost at API prices", "");
    if rows.is_empty() {
        println!("Nothing recorded in this period.");
    }
    for (name, t) in rows {
        let cached =
            if t.input == 0 { "-".to_string() } else { format!("{:.0}%", 100. * t.cached as f64 / t.input as f64) };
        let cost = dollars(t.cost) + if t.unpriced > 0 { " + unpriced" } else { "" };
        println!(
            "{name:width$}  {:>8}  {:>6}  {:>7.2}M  {cached:>6}  {:>7.3}M  {cost}",
            t.sessions.len(),
            t.calls,
            t.input as f64 / 1e6,
            t.output as f64 / 1e6
        );
    }
    0
}
