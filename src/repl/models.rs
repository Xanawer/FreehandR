//! Provider-aware model names and reasoning levels. Never hold the renderer while a picker waits for input.
use super::Repl;
use crate::runtime::{pricing, providers};
use crate::tui::{self, Choice, Choices};
use crate::{chat, models, session, util};
use serde_json::Value;

/// A model of another saved connection.
struct Other {
    id: String,
    connection: String,
    model: String,
}

fn label<'a>(level: &'a str, offered: &[&str]) -> &'a str {
    match level {
        "none" => "off",
        "high" if offered == ["none", "high"] => "on",
        name => name,
    }
}

fn names(offered: &[&str]) -> String {
    let Some((last, others)) = offered.split_last() else { return String::new() };
    let last = label(last, offered);
    if others.is_empty() {
        return last.to_string();
    }
    let before = others.iter().map(|e| label(e, offered)).collect::<Vec<_>>().join(", ");
    format!("{before} or {last}")
}

/// A service's alias for a model at a fixed effort ends in the level, as in "claude-opus-5-5-high".
const EFFORT_SUFFIXES: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

/// A model as people say it. The exact ID stays beside it in the picker, because the name leaves out the
/// gateway prefix and the date that tell two entries apart.
fn readable(id: &str) -> String {
    let name = crate::modelicons::label(id);
    if name.trim().is_empty() {
        return id.to_owned();
    }
    let level = EFFORT_SUFFIXES.iter().find(|level| {
        id.to_lowercase().ends_with(&format!("-{level}")) && name.to_lowercase().ends_with(&format!(" {level}"))
    });
    let base = level.and_then(|level| name.get(..name.len() - level.len() - 1));
    match (base, level) {
        (Some(base), Some(level)) => format!("{base} ({level} effort)"),
        _ => name,
    }
}

/// Rows for the full-screen model picker: a readable name, then the ID that `/model` takes and the session saves.
fn picker_rows(models: &[String], current: &str) -> Vec<(String, String)> {
    let detail = |m: &String| if m == current { format!("{m} · current") } else { m.clone() };
    models.iter().map(|m| (readable(m), detail(m))).collect()
}

/// Upstream displays six significant digits in dollars per million tokens.
fn amount(rate: &Value) -> String {
    let Some(price) = rate.as_f64().filter(|n| (0.0..1e300).contains(n)) else { return "—".into() };
    let value = price * 1e6;
    let scientific = format!("{value:.5e}");
    let (digits, exp) = scientific.split_once('e').unwrap();
    let exponent: i32 = exp.parse().unwrap();
    if !(-4..6).contains(&exponent) {
        let digits = digits.trim_end_matches('0').trim_end_matches('.');
        return format!("${digits}e{exponent:+03}");
    }
    let fixed = format!("{value:.*}", (5 - exponent) as usize);
    let number = if fixed.contains('.') { fixed.trim_end_matches('0').trim_end_matches('.') } else { &fixed };
    format!("${number}")
}

fn price_hint(model: &str, catalog: Option<&util::Obj>) -> Option<String> {
    let rate = pricing::lookup(&pricing::base_model(model)).or_else(|| pricing::catalog_pricing(model, catalog?))?;
    let [input, read, write, output] = ["input", "cached_input", "cache_write", "output"].map(|key| amount(&rate[key]));
    Some(format!("in {input}  read {read}  write {write}  out {output}"))
}

/// As in difflib, compare the longest matching block, then the unmatched pieces on either side.
fn matched(a: &[char], b: &[char]) -> usize {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    let (mut i, mut j, mut best) = (0, 0, 0);
    let mut row = vec![0; b.len() + 1];
    for (x, c) in a.iter().enumerate() {
        let mut prev = 0;
        for (y, d) in b.iter().enumerate() {
            let next = if c == d { prev + 1 } else { 0 };
            prev = row[y + 1];
            row[y + 1] = next;
            if next > best {
                (i, j, best) = (x + 1 - next, y + 1 - next, next)
            }
        }
    }
    if best == 0 {
        return 0;
    }
    best + matched(&a[..i], &b[..j]) + matched(&a[i + best..], &b[j + best..])
}

pub(super) fn close(wanted: &str, available: &[String], cutoff: f64) -> Vec<String> {
    let a: Vec<_> = wanted.chars().take(256).collect();
    let mut scored = vec![];
    for name in available {
        let b: Vec<_> = name.chars().take(256).collect();
        if a.len().min(b.len()) * 5 < a.len() + b.len() {
            continue;
        }
        let score = 2.0 * matched(&b, &a) as f64 / (a.len() + b.len()).max(1) as f64;
        if score >= cutoff {
            scored.push((score, name))
        }
    }
    scored.sort_by(|(x, a), (y, b)| y.total_cmp(x).then_with(|| b.cmp(a)));
    scored.into_iter().take(3).map(|(_, m)| m.clone()).collect()
}

/// Apply the plan's daily metadata refresh between turns. A delayed reply belongs only to the
/// connection, model and automatic window for which it was requested.
pub(super) struct WindowRefresh {
    request: models::Pending,
    scope: String,
    model: String,
    previous: Value,
}

impl WindowRefresh {
    fn new(cfg: &models::Config, request: models::Pending) -> Self {
        Self {
            request,
            scope: models::scope(cfg),
            model: cfg.get("model").and_then(Value::as_str).unwrap_or_default().into(),
            previous: cfg.get("context_window").cloned().unwrap_or_default(),
        }
    }

    fn still_current(&self, cfg: &models::Config) -> bool {
        cfg.get("model").is_some_and(|m| m == &self.model)
            && cfg.get("context_window").unwrap_or(&Value::Null) == &self.previous
            && models::scope(cfg) == self.scope
            && !util::truthy(cfg.get("model_defaults").and_then(|m| m.get("context_window")))
            && !util::truthy(
                cfg.get("model_options").and_then(|m| m.get(&self.model)).and_then(|m| m.get("context_window")),
            )
    }
}

impl Repl {
    pub(super) fn start_discovery(&mut self) {
        let cfg = &self.agent.cfg;
        if session::saved_models(cfg).is_some() {
            return;
        }
        let stale = models::plan_catalog(cfg) && session::models_stale();
        let request = models::warm(cfg);
        self.window_refresh = request.filter(|_| stale).map(|r| WindowRefresh::new(cfg, r));
    }

    pub(super) fn refresh_window(&mut self) {
        let Some(refresh) = self.window_refresh.take_if(|r| r.request.get().is_some()) else { return };
        if !matches!(refresh.request.get(), Some(Ok(_))) || !refresh.still_current(&self.agent.cfg) {
            return;
        }
        let Some(window) = session::context_window(&refresh.model).map(Value::from) else { return };
        if window == refresh.previous {
            return;
        }
        let Ok(_lock) = self.agent.session_lock() else { return };
        let path = self.dir.join("config.json");
        let Ok(mut saved) = util::read_json(&path) else { return };
        if !saved.as_object().is_some_and(|cfg| refresh.still_current(cfg)) {
            return;
        }
        saved["context_window"] = window.clone();
        if util::write_json_ascii(&path, &saved).is_ok() {
            self.agent.cfg.insert("context_window".into(), window);
        }
    }

    fn effort(&self) -> &str {
        self.agent.cfg.get("reasoning_effort").and_then(Value::as_str).unwrap_or("None")
    }

    pub(super) fn set_effort(&mut self, arg: &str) {
        let offered = session::model_efforts(&self.agent.cfg, None);
        let model = self.agent.model();
        if offered.is_empty() {
            return self.report(&format!("The reasoning effort of {model} cannot be set."), "dim");
        }
        let current = self.effort();
        let arg = match arg {
            "off" => "none",
            "on" if offered == ["none", "high"] => "high",
            "" => {
                let rows = offered
                    .iter()
                    .map(|&e| {
                        (
                            label(e, &offered).to_string(),
                            if e == current { "current".to_string() } else { String::new() },
                        )
                    })
                    .collect();
                let index = offered.iter().position(|&e| e == current).unwrap_or(0);
                let picker = Choices::new("Reasoning effort", rows).initial(index).fixed();
                self.log.as_ref().and_then(|l| picker.pick(l)).map(|i| offered[i]).unwrap_or("")
            }
            other => other,
        };
        if offered.contains(&arg) {
            if let Err(e) = chat::set_effort(&mut self.agent, &self.dir, arg) {
                self.report(&e, "err")
            }
        } else if !arg.is_empty() {
            self.report(&format!("{model} takes the effort {}", names(&offered)), "err");
        }
        self.report(&format!("Reasoning effort: {}", label(self.effort(), &offered)), "");
    }

    fn models(&mut self) -> Vec<String> {
        if let Some(saved) = session::saved_models(&self.agent.cfg) {
            return saved;
        }
        let scope = models::scope(&self.agent.cfg);
        if let Some((_, list)) = self.models.as_ref().filter(|(key, m)| key == &scope && !m.is_empty()) {
            return list.clone();
        }
        let cfg = self.agent.cfg.clone();
        let got = match &self.log {
            Some(log) if !models::ready(&cfg) => tui::wait(log, "Listing the models", move |_, _| models::list(&cfg)),
            _ => Some(models::list(&cfg)),
        };
        match got {
            Some(Ok(list)) => {
                self.models = Some((scope, list.clone()));
                list
            }
            Some(Err(error)) => {
                self.report(&error, "err");
                vec![]
            }
            None => vec![],
        }
    }

    pub(super) fn choose_model(&mut self) {
        self.set_model("")
    }

    /// The models of the other saved connections, asked for at once. One that does not answer hides only its own.
    fn other_models(&self, log: &tui::ScreenLog) -> Vec<Other> {
        let current = self.agent.cfg.get("connection_id").and_then(Value::as_str).unwrap_or("");
        let found: Vec<_> = chat::connection::others(current)
            .into_iter()
            .filter(|(_, _, cfg)| session::credentials_problem(cfg).is_none())
            .collect();
        if found.is_empty() {
            return vec![];
        }
        let work = move |_, _| {
            let asks: Vec<_> = found
                .into_iter()
                .map(|(id, connection, cfg)| {
                    std::thread::spawn(move || {
                        let names = session::saved_models(&cfg).or_else(|| models::list(&cfg).ok()).unwrap_or_default();
                        let own = |model| Other { id: id.clone(), connection: connection.clone(), model };
                        names.into_iter().map(own).collect::<Vec<_>>()
                    })
                })
                .collect();
            asks.into_iter().filter_map(|t| t.join().ok()).flatten().collect()
        };
        tui::wait(log, "Listing the models of your other connections", work).unwrap_or_default()
    }

    /// Go on with this conversation on another connection. The default for new sessions stays what it was.
    fn move_to(&mut self, other: &Other) {
        let Some(log) = &self.log else { return };
        if !self.agent.items.is_empty() {
            let rows = vec![
                ("Stay on this connection".to_string(), String::new()),
                (format!("Continue on {}", other.connection), "it gets this conversation, with tool results".into()),
            ];
            let title = format!("Send this conversation to {}?", other.connection);
            if Choices::new(&title, rows).fixed().pick(log) != Some(1) {
                return;
            }
        }
        self.catch_up_unless_running();
        let moved = chat::connection::Target::prepare(&other.id, &other.model).and_then(|t| t.apply(&mut self.agent));
        if let Err(e) = moved {
            return self.report(&e, "err");
        }
        self.all_shown();
        self.report(&format!("This session now uses {}; new ones keep their default.", other.connection), "dim");
    }

    fn model_choice(&mut self, arg: &str) -> Option<String> {
        let current = self.agent.model();
        if !arg.is_empty() && current == arg {
            return Some(current);
        }
        let models = self.models();
        if arg.is_empty() {
            if models.is_empty() {
                self.report("/model NAME switches to another model.", "dim");
                return None;
            }
            let Some(log) = &self.log else {
                // This picker returns the first column, so it must stay the exact ID.
                let rows = models
                    .iter()
                    .map(|m| (m.clone(), if m == &current { "current".into() } else { String::new() }))
                    .collect();
                return tui::pick(&mut tui::Picker::new("Switch model", rows, &current)).ok().flatten();
            };
            let others = self.other_models(log);
            let heading = if others.is_empty() {
                "Used for this session and new ones · type any ID, listed or not"
            } else {
                "Used for this session and new ones · a model of another connection moves only this session there"
            };
            let at = models.iter().position(|m| m == &current).unwrap_or(0);
            let mut rows = picker_rows(&models, &current);
            rows.extend(others.iter().map(|o| (readable(&o.model), format!("{} · {}", o.connection, o.model))));
            let ids: Vec<_> = models.iter().chain(others.iter().map(|o| &o.model)).cloned().collect();
            let cache = session::models_cache_arc();
            let catalog = cache.get("models").and_then(Value::as_object);
            let mut heading = heading.to_string();
            let mut priced = false;
            for ((_, detail), id) in rows.iter_mut().zip(&ids) {
                if let Some(hint) = price_hint(id, catalog) {
                    detail.push_str("  ");
                    detail.push_str(&hint);
                    priced = true;
                }
            }
            if priced {
                heading.push_str("\nStandard USD / 1M tokens · read/write = cache");
            }
            let choice = Choices::new("Model", rows)
                .initial(at)
                .subtitle(&heading)
                .values(ids)
                .typed("Use “{}”", "an ID the service did not list")
                .choose(log);
            return match choice {
                Choice::Typed(name) => {
                    if let Some((_, list)) = &mut self.models {
                        list.push(name.clone())
                    }
                    Some(name)
                }
                Choice::Row(i) if i >= models.len() => {
                    self.move_to(&others[i - models.len()]);
                    None
                }
                Choice::Row(i) => Some(models[i].clone()),
                _ => None,
            };
        }
        if !models.is_empty() && !models.iter().any(|m| m == arg) {
            let log = self.log.as_ref()?;
            let similar = close(arg, &models, 0.4);
            let mut rows: Vec<_> = similar.iter().map(|s| (s.clone(), String::new())).collect();
            rows.push((format!("Use {arg} anyway"), "the service did not list it".into()));
            rows.push((format!("Keep {current}"), String::new()));
            let subtitle = if similar.is_empty() { "" } else { "Did you mean one of these?" };
            let title = format!("{arg} is not a model this service lists");
            let i = Choices::new(&title, rows).subtitle(subtitle).pick(log)?;
            if i != similar.len() {
                return similar.get(i).cloned();
            }
        }
        Some(arg.to_owned())
    }

    pub(super) fn set_model(&mut self, arg: &str) {
        if let Some(name) = self.model_choice(arg) {
            self.catch_up_unless_running();
            let effort = self.effort().to_string();
            let previous = self.agent.provider.name();
            let had_items = !self.agent.items.is_empty();
            if let Err(e) = chat::switch_model(&mut self.agent, &self.dir, &name) {
                return self.report(&e, "err");
            }
            self.all_shown(); // changing the API takes up and reports an edit made with /context
            if had_items && previous != self.agent.provider.name() {
                let api = providers::format_name(self.agent.provider.name());
                self.report(
                    &format!(
                        "Switched to the {api} API; the transcript was converted and earlier \
                    reasoning left out."
                    ),
                    "dim",
                )
            }
            let offered = session::model_efforts(&self.agent.cfg, None);
            if !offered.is_empty() && self.effort() != effort {
                let (from, to) = (label(&effort, &offered), label(self.effort(), &offered));
                self.report(&format!("Reasoning effort: {from} → {to} ({name} takes {})", names(&offered)), "dim")
            }
        }
        self.report(&format!("Model: {}", self.agent.model()), "");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_plan_refresh_updates_only_the_original_sessions_automatic_window() {
        use crate::util::{read_json, write_json_ascii};
        use serde_json::json;
        for change in ["none", "disk", "model", "route", "window", "pinned", "options", "blocked", "offline"] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.json");
            let mut config = json!({
                "provider":providers::RESPONSES, "api_base":providers::defaults(providers::RESPONSES).0,
                "auth":"chatgpt", "model":"gpt-6.1-sol", "workdir":tmp.path(), "context_window":2048,
                "title":"café"});
            if change == "pinned" {
                config["model_defaults"] = json!({"context_window":2048});
            }
            if change == "options" {
                config["model_options"] = json!({"gpt-6.1-sol":{"context_window":2048}});
            }
            write_json_ascii(&path, &config).unwrap();
            let mut repl = Repl::open(tmp.path(), tmp.path()).unwrap();
            // Complete the shared lookup by hand. No sign-in or service request is made.
            let result = models::Pending::default();
            repl.window_refresh = Some(WindowRefresh::new(&repl.agent.cfg, result.clone()));
            repl.refresh_window();
            assert!(repl.window_refresh.is_some());
            let guard = (change == "blocked").then(|| repl.agent.session_lock().unwrap());
            match change {
                "disk" => config["context_window"] = json!(1024),
                "model" => config["model"] = json!("gpt-6.2-sol"),
                "route" => config["api_base"] = json!("https://example.invalid"),
                "window" => {
                    repl.agent.cfg.insert("context_window".into(), json!(4096));
                }
                _ => {}
            }
            config["title"] = json!("edited café");
            write_json_ascii(&path, &config).unwrap();
            let reply = if change == "offline" {
                Err(models::DiscoveryError { code: "network", message: "offline".into(), status: None })
            } else {
                Ok(vec!["gpt-6.1-sol".into()])
            };
            result.set(reply).unwrap();
            repl.refresh_window();
            drop(guard);
            if change == "none" {
                config["context_window"] = json!(session::context_window("gpt-6.1-sol").unwrap());
                assert_ne!(config["context_window"], 2048);
                assert_eq!(repl.agent.cfg["context_window"], config["context_window"]);
            } else {
                assert_eq!(repl.agent.cfg["context_window"], if change == "window" { 4096 } else { 2048 }, "{change}");
            }
            assert_eq!(read_json(&path).unwrap(), config, "{change}");
            assert!(std::fs::read_to_string(&path).unwrap().is_ascii());
        }
    }

    #[test]
    fn price_hints_distinguish_missing_rates_from_zero_and_use_standard_units() {
        let catalog = serde_json::json!({"next":{"pricing":{"input":0.0,"output":1.234567e-6,"cache_write":-1}}});
        assert_eq!(price_hint("gw-next", catalog.as_object()).unwrap(), "in $0  read —  write —  out $1.23457");
        assert_eq!(price_hint("gw-gpt-6.1-sol", None).unwrap(), "in $2  read $0.1  write $2.5  out $10");
        assert_eq!(price_hint("unknown", None), None);
        assert_eq!(amount(&serde_json::json!(1e-12)), "$1e-06");
        assert_eq!(amount(&serde_json::json!(0.12345)), "$123450");
    }

    #[test]
    fn the_model_picker_shows_a_readable_name_beside_the_exact_id() {
        let models: Vec<String> = [
            "claude-opus-4-5-20251101",
            "claude-opus-5-5",
            "claude-opus-5-5-high",
            "jz/claude-opus-5-5",
            "o3-mini-high",
        ]
        .map(String::from)
        .into();
        let rows = picker_rows(&models, "claude-opus-5-5");
        let pairs: Vec<_> = rows.iter().map(|(name, id)| (name.as_str(), id.as_str())).collect();
        assert_eq!(
            pairs,
            [
                ("Claude Opus 4.5", "claude-opus-4-5-20251101"),
                ("Claude Opus 5.5", "claude-opus-5-5 · current"),
                ("Claude Opus 5.5 (high effort)", "claude-opus-5-5-high"),
                ("Claude Opus 5.5", "jz/claude-opus-5-5"),
                ("o3-mini-high", "o3-mini-high"),
            ]
        );
        assert_eq!(readable("gemini-4-hydrogen-tiered-xhigh"), "Gemini 4 Hydrogen Tiered (xhigh effort)");
        assert_eq!(readable("gateway/"), "gateway/");
    }

    #[test]
    fn typo_suggestions_prioritize_the_closest_model_and_efforts_use_toggle_labels() {
        let list = vec!["gpt-6".into(), "unrelated".into(), "gpt-6.1-sol".into()];
        assert_eq!(close("gpt-6.1-so", &list, 0.4), ["gpt-6.1-sol", "gpt-6"]);
        assert_eq!(names(&["none", "high"]), "off or on");
        assert_eq!(names(&["none", "low", "high"]), "off, low or high");
    }
}
