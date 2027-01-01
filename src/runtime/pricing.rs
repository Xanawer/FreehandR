//! USD per token, the prices the model sees in its status line; unknown models show no cost rather than a wrong one.
//!
//! Same table as the Python runtime (agent.PRICING). A request with more than `long_above` (default
//! LONG_CONTEXT_ABOVE) input tokens is billed entirely at its "long" rates. `pricing_per_token` in a session's
//! config.json overrides this table.

use crate::util::float;
use serde_json::{Map, Value};
use std::sync::OnceLock;

pub const LONG_CONTEXT_ABOVE: i64 = 272_000;

fn per_million(inp: f64, cached: f64, write: f64, out: f64) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("input".into(), float(inp / 1e6));
    m.insert("cached_input".into(), float(cached / 1e6));
    m.insert("cache_write".into(), float(write / 1e6));
    m.insert("output".into(), float(out / 1e6));
    m
}

type Rates = (f64, f64, f64, f64);

fn entry(base: Rates, long: Option<(Rates, Option<i64>)>) -> Value {
    let mut m = per_million(base.0, base.1, base.2, base.3);
    if let Some((l, above)) = long {
        m.insert("long".into(), Value::Object(per_million(l.0, l.1, l.2, l.3)));
        if let Some(a) = above {
            m.insert("long_above".into(), Value::from(a));
        }
    }
    Value::Object(m)
}

pub fn table() -> &'static Vec<(&'static str, Value)> {
    static T: OnceLock<Vec<(&'static str, Value)>> = OnceLock::new();
    T.get_or_init(|| {
        let l = |r: Rates| Some((r, None));
        let la = |r: Rates, a: i64| Some((r, Some(a)));
        vec![
            ("gpt-6.2-astra", entry((8.0, 0.40, 10.0, 40.0), l((16.0, 0.80, 20.0, 60.0)))),
            ("gpt-6.2-sol", entry((2.0, 0.10, 2.50, 10.0), l((4.0, 0.20, 5.0, 15.0)))),
            ("gpt-6.1-sol", entry((2.0, 0.10, 2.50, 10.0), l((4.0, 0.20, 5.0, 15.0)))),
            ("gpt-6.1-terra", entry((1.0, 0.05, 1.25, 5.0), l((2.0, 0.10, 2.50, 7.50)))),
            ("gpt-6-astra", entry((10.0, 1.0, 12.50, 50.0), l((20.0, 2.0, 25.0, 75.0)))),
            ("gpt-6-sol", entry((2.0, 0.20, 2.50, 10.0), l((4.0, 0.40, 5.0, 15.0)))),
            ("gpt-6-luna", entry((0.10, 0.01, 0.125, 0.50), l((0.20, 0.02, 0.25, 0.75)))),
            ("gpt-5.6-sol", entry((4.0, 0.40, 5.0, 20.0), l((8.0, 0.80, 10.0, 30.0)))),
            ("gpt-5.6-terra", entry((2.0, 0.20, 2.50, 12.0), l((4.0, 0.40, 5.0, 18.0)))),
            ("gpt-5.6-luna", entry((0.20, 0.02, 0.25, 1.20), l((0.40, 0.04, 0.50, 1.80)))),
            ("claude-fable-5-2", entry((8.0, 0.20, 10.0, 40.0), None)),
            ("claude-fable-5-1", entry((10.0, 0.25, 12.50, 50.0), None)),
            ("claude-fable-5", entry((10.0, 1.0, 12.50, 50.0), None)),
            ("claude-opus-5-5", entry((4.0, 0.20, 5.0, 20.0), None)),
            ("claude-opus-5", entry((5.0, 0.50, 6.25, 25.0), None)),
            ("claude-opus-4-8", entry((5.0, 0.50, 6.25, 25.0), None)),
            ("claude-opus-4-7", entry((5.0, 0.50, 6.25, 25.0), None)),
            ("claude-opus-4-6", entry((5.0, 0.50, 6.25, 25.0), None)),
            ("claude-sonnet-4-6", entry((3.0, 0.30, 3.75, 15.0), None)),
            ("claude-sonnet-5-5", entry((2.0, 0.20, 2.50, 10.0), None)),
            ("claude-sonnet-5", entry((2.0, 0.20, 2.50, 10.0), None)),
            ("claude-haiku-5-5", entry((0.10, 0.01, 0.125, 0.50), la((0.50, 0.05, 0.625, 2.50), 100_000))),
            ("claude-haiku-4-5", entry((1.0, 0.10, 1.25, 5.0), None)),
            ("claude-sonnet-4-5", entry((3.0, 0.30, 3.75, 15.0), None)),
            ("claude-opus-4-5", entry((5.0, 0.50, 6.25, 25.0), None)),
            ("gemini-4-neon", entry((3.00, 0.15, 3.00, 15.00), None)),
            ("gemini-4-hydrogen", entry((1.50, 0.075, 1.50, 7.50), None)),
            ("gemini-4-carbon", entry((2.00, 0.10, 2.00, 10.00), None)),
            ("gemini-4-argon", entry((2.00, 0.10, 2.00, 10.00), None)),
            ("gemini-2.5-pro", entry((1.25, 0.125, 1.25, 10.0), la((2.50, 0.25, 2.50, 15.0), 200_000))),
            ("gemini-2.5-flash", entry((0.30, 0.03, 0.30, 2.50), None)),
            ("gemini-2.5-flash-lite", entry((0.10, 0.01, 0.10, 0.40), None)),
            ("deepseek-v4-pro", entry((0.66, 0.022, 0.66, 1.98), None)),
            ("deepseek-v4.1-flash", entry((0.15, 0.003, 0.15, 0.60), None)),
            ("deepseek-v4-flash", entry((0.15, 0.003, 0.15, 0.60), None)),
            ("deepseek-chat", entry((0.28, 0.028, 0.28, 0.42), None)),
            ("deepseek-reasoner", entry((0.28, 0.028, 0.28, 0.42), None)),
            ("kimi-k3.1-pro", entry((2.00, 0.20, 2.00, 10.00), None)),
            ("kimi-k3", entry((2.00, 0.20, 3.00, 10.00), None)),
            ("kimi-k2.7-code", entry((0.60, 0.10, 0.60, 3.50), None)),
            ("kimi-k2.6", entry((0.60, 0.10, 0.60, 3.00), None)),
            ("qwen3.8-max", entry((2.00, 0.25, 2.50, 6.00), None)),
            ("qwen3.8-flash", entry((0.15, 0.016, 0.20, 0.47), None)),
            ("glm-5.3", entry((1.40, 0.26, 1.40, 4.40), None)),
            ("glm-5", entry((1.00, 0.20, 1.00, 3.20), None)),
            ("glm-4.7", entry((0.60, 0.11, 0.60, 2.20), None)),
            ("minimax-m3", entry((0.30, 0.06, 0.30, 1.20), la((0.60, 0.12, 0.60, 2.40), 512_000))),
            ("minimax-m3.1-flash", entry((0.15, 0.015, 0.15, 0.60), None)),
            ("mistral-large-4", entry((0.70, 0.07, 0.70, 2.10), None)),
            ("gpt-oss-120b", entry((0.15, 0.075, 0.15, 0.60), None)),
            ("grok-4.7", entry((2.00, 0.50, 2.00, 6.00), la((4.00, 1.00, 4.00, 12.00), 200_000))),
            ("grok-4", entry((3.00, 0.75, 3.00, 15.00), None)),
        ]
    })
}

pub fn lookup(name: &str) -> Option<&'static Value> {
    table().iter().find(|(k, _)| *k == name).map(|(_, v)| v)
}

fn model_slug(model: &str) -> &str {
    let name = model.split('@').next().unwrap_or("");
    name.rsplit('/').next().unwrap_or("").split(':').next().unwrap_or("")
}

/// The model's own name without a gateway or provider prefix, for the built-in tables: gw-gpt-6-astra ->
/// gpt-6-astra, deepseek/deepseek-reasoner -> deepseek-reasoner, my-gateway-claude-opus-5-5 -> claude-opus-5-5.
pub fn base_model(model: &str) -> String {
    let slug = model_slug(model);
    let low = slug.to_lowercase();
    if lookup(&low).is_some() {
        return low;
    }
    for fam in ["claude-", "gemini-", "deepseek-", "kimi-", "qwen", "glm-", "minimax-", "grok-"] {
        if let Some(i) = low.find(fam) {
            return low[i..].to_string();
        }
    }
    table()
        .iter()
        .map(|(k, _)| *k)
        .filter(|k| low.strip_suffix(k).is_some_and(|p| p.ends_with('-')))
        .max_by_key(|k| k.len())
        .map(str::to_string)
        .unwrap_or_else(|| slug.to_string())
}

/// Per-token pricing from models.json (populated by `freehand models --sync`), when not in the table.
pub fn cached_pricing(model: &str) -> Option<Value> {
    let cache = crate::session::models_cache_arc();
    catalog_pricing(model, cache.get("models")?.as_object()?).cloned()
}

pub(crate) fn catalog_pricing<'a>(model: &str, models: &'a Map<String, Value>) -> Option<&'a Value> {
    // A synced model can be newer than the built-in family list. Try the longest suffix first.
    let mut slug = model_slug(model);
    let rate = |key: &str| models.get(key)?.get("pricing").filter(|v| v.is_object());
    if let Some(exact) = rate(model) {
        return Some(exact);
    }
    while !slug.is_empty() {
        if let Some(price) = rate(slug).or_else(|| rate(&slug.to_lowercase())) {
            return Some(price);
        }
        let Some((_, suffix)) = slug.split_once('-') else { break };
        slug = suffix;
    }
    // Keep matching known families even when the gateway omits the separator.
    rate(&base_model(model))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_model_strips_prefixes() {
        assert_eq!(base_model("gw-gpt-6-astra"), "gpt-6-astra");
        assert_eq!(base_model("deepseek/deepseek-reasoner"), "deepseek-reasoner");
        assert_eq!(base_model("my-gateway-claude-opus-5-5"), "claude-opus-5-5");
        assert_eq!(base_model("GPT-6-SOL"), "gpt-6-sol");
        assert_eq!(base_model("gw/gpt-6-astra@team-a"), "gpt-6-astra");
        assert_eq!(base_model("unknown-model"), "unknown-model");
    }

    #[test]
    fn rates_are_per_token() {
        let p = lookup("claude-opus-5-5").unwrap();
        assert_eq!(p["input"].as_f64().unwrap(), 4.0 / 1e6);
        assert_eq!(lookup("claude-haiku-5-5").unwrap()["long_above"], 100_000);
    }
}
