//! Offline capabilities bundled with Freehand and public fields imported by an explicit catalog sync.
//! Host-specific reasoning options intentionally remain separate from model limits.
use crate::runtime::{pricing::base_model, providers};
use crate::util::{self, s};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use url::Url;

pub const PERSISTENT: &str = "persistent";
pub const LEVELS: &[&str] = &["none", "low", "medium", "high", "xhigh", "max", PERSISTENT];
pub const DEFAULT_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const LIMITS: [&str; 2] = ["context_window", "max_output_tokens"];

include!(concat!(env!("OUT_DIR"), "/bundled_metadata.rs"));

fn bundled_model(model: &str) -> Option<BundledModel> {
    BUNDLED_MODELS.binary_search_by_key(&model, |&(k, _)| k).ok().map(|i| BUNDLED_MODELS[i].1)
}

fn bundled_effort(service: &str, model: &str) -> Option<&'static str> {
    let i = BUNDLED_EFFORTS.binary_search_by_key(&service, |&(k, _)| k).ok()?;
    let table = BUNDLED_EFFORTS[i].1;
    table.binary_search_by_key(&model, |&(k, _)| k).ok().map(|j| table[j].1)
}

pub(crate) fn bundled_context_window(model: &str) -> Option<u64> {
    bundled_model(model).and_then(|m| (m.context_window > 0).then_some(m.context_window as u64))
}
const HOST_PROVIDERS: &[(&str, &str)] = &[
    ("api.openai.com", "openai"),
    ("chatgpt.com", "openai"),
    ("api.anthropic.com", "anthropic"),
    ("generativelanguage.googleapis.com", "google"),
    ("api.x.ai", "xai"),
    ("api.groq.com", "groq"),
    ("api.mistral.ai", "mistral"),
    ("amazonaws.com", "amazon-bedrock"),
    ("openai.azure.com", "azure"),
    ("services.ai.azure.com", "azure-cognitive-services"),
    ("services.ai.azure.com", "azure"),
    ("aiplatform.googleapis.com", "google-vertex"),
    ("aiplatform.googleapis.com", "google-vertex-anthropic"),
];

type Object = Map<String, Value>;

fn modalities(value: &Value) -> Option<BTreeSet<&str>> {
    let arr = value.as_array().filter(|a| !a.is_empty())?;
    arr.iter().map(|m| m.as_str().filter(|s| !s.is_empty())).collect()
}

pub fn clean(value: &Value) -> Object {
    let mut out = Map::new();
    for k in LIMITS {
        if let Some(n) = value[k].as_u64().filter(|n| (1..=100_000_000).contains(n)) {
            out.insert(k.into(), json!(n));
        }
    }
    if let Some(inputs) = modalities(&value["input_modalities"]) {
        out.insert("input_modalities".into(), json!(inputs));
    }
    if let Some(b) = value["reasoning"].as_bool() {
        out.insert("reasoning".into(), json!(b));
    }
    out
}

pub fn lookup(model: &str) -> Object {
    let Some(m) = bundled_model(model) else { return Map::new() };
    let mut out = Map::new();
    if m.context_window > 0 {
        out.insert("context_window".into(), json!(m.context_window));
    }
    if m.max_output_tokens > 0 {
        out.insert("max_output_tokens".into(), json!(m.max_output_tokens));
    }
    if m.modalities_mask != 0 {
        let mods: Vec<Value> = BUNDLED_MODALITIES
            .iter()
            .enumerate()
            .filter(|(i, _)| (m.modalities_mask & (1u32 << i)) != 0)
            .map(|(_, &name)| Value::String(name.to_string()))
            .collect();
        out.insert("input_modalities".into(), Value::Array(mods));
    }
    match m.reasoning {
        1 => {
            out.insert("reasoning".into(), Value::Bool(false));
        }
        2 => {
            out.insert("reasoning".into(), Value::Bool(true));
        }
        _ => {}
    }
    out
}

fn capabilities(info: &Value) -> Object {
    clean(&json!({"context_window":info["limit"]["context"],"max_output_tokens":info["limit"]["output"],
        "input_modalities":info["modalities"]["input"],"reasoning":info["reasoning"]}))
}

fn merge(entries: &[Object]) -> Value {
    let mut out = Map::new();
    for key in LIMITS {
        if let Some(n) = entries.iter().filter_map(|e| e.get(key)?.as_u64()).min() {
            out.insert(key.into(), json!(n));
        }
    }
    let inputs = entries.iter().filter_map(|e| modalities(e.get("input_modalities")?)).reduce(|mut a, b| {
        a.retain(|m| b.contains(m));
        a
    });
    if let Some(set) = inputs.filter(|set| !set.is_empty()) {
        out.insert("input_modalities".into(), json!(set));
    }
    if let Some(b) = entries.iter().filter_map(|e| e.get("reasoning")?.as_bool()).reduce(|a, b| a && b) {
        out.insert("reasoning".into(), json!(b));
    }
    Value::Object(out)
}

fn models(catalog: &Value) -> impl Iterator<Item = (&String, &Value)> {
    catalog
        .as_object()
        .into_iter()
        .flat_map(|d| d.values())
        .filter_map(|v| v["models"].as_object())
        .flatten()
        .filter(|(_, m)| m.is_object())
}

/// Services publish different limits for a model. Use their lower bound and never shadow an exact slug.
pub fn build(catalog: &Value) -> Object {
    let mut groups = BTreeMap::new();
    for (model, info) in models(catalog) {
        let fields = capabilities(info);
        if !model.is_empty() && !fields.is_empty() {
            groups.entry(model.as_str()).or_insert_with(Vec::new).push(fields);
        }
    }
    let mut aliases = BTreeMap::new();
    for (&model, entries) in &groups {
        let bare = model.rsplit('/').next().unwrap_or_default();
        if !bare.is_empty() && !groups.contains_key(bare) {
            aliases.entry(bare).or_insert_with(Vec::new).extend(entries.iter().cloned());
        }
    }
    groups.extend(aliases);
    groups.into_iter().map(|(name, entries)| (name.to_string(), merge(&entries))).collect()
}

pub fn effort_levels(options: &Value) -> Option<String> {
    let options = options.as_array()?;
    let mut known = options.is_empty();
    let mut toggle = false;
    let mut values = BTreeSet::new();
    for option in options {
        match s(option, "type") {
            "toggle" => {
                toggle = true;
                known = true;
            }
            "effort" => {
                if let Some(v) = option["values"].as_array() {
                    known = true;
                    values.extend(v.iter().filter_map(Value::as_str).filter(|s| LEVELS.contains(s)));
                }
            }
            _ => {}
        }
    }
    if toggle {
        values.insert("none");
        if values.len() == 1 {
            values.insert("high");
        }
    }
    known.then(|| LEVELS.iter().copied().filter(|s| values.contains(s)).collect::<Vec<_>>().join(" "))
}

pub(crate) fn host(base: &str) -> Option<String> {
    Url::parse(base).ok()?.host_str().map(|h| h.to_ascii_lowercase())
}

/// The Codex catalog contains provider-specific tool names and prompts. Import only recognized effort IDs.
pub(crate) fn codex_efforts(row: &Value) -> Option<String> {
    let choices = row["supported_reasoning_levels"].as_array()?;
    let levels: Vec<_> = LEVELS.iter().copied().filter(|e| choices.iter().any(|c| c["effort"] == *e)).collect();
    (!levels.is_empty()).then(|| levels.join(" "))
}

pub fn build_efforts(catalog: &Value) -> Value {
    let mut result = Map::new();
    let providers: BTreeMap<_, _> = catalog.as_object().into_iter().flatten().collect();
    for (name, provider) in providers {
        let Some(models) = provider["models"].as_object() else { continue };
        let key = host(s(provider, "api")).unwrap_or_else(|| name.clone());
        for (model, info) in models {
            if let Some(mut levels) = effort_levels(&info["reasoning_options"]) {
                let table = result.entry(key.clone()).or_insert_with(|| json!({}));
                if let Some(previous) = table[model].as_str() {
                    levels = previous
                        .split_whitespace()
                        .filter(|level| levels.split_whitespace().any(|v| v == *level))
                        .collect::<Vec<_>>()
                        .join(" ");
                }
                table[model] = json!(levels);
            }
        }
    }
    Value::Object(result)
}

fn level(value: &str) -> Option<&'static str> {
    LEVELS.iter().copied().find(|s| *s == value)
}

fn parse_levels(levels: &str) -> Option<Vec<&'static str>> {
    levels.split_whitespace().map(level).collect()
}

pub fn efforts(cached: Option<&Value>, base: &str, model: &str) -> Option<Vec<&'static str>> {
    let host = host(base)?;
    if model.is_empty() {
        return None;
    }
    let mut services: [&str; 4] = [""; 4];
    let mut svc_len = 0;
    for &(suffix, name) in HOST_PROVIDERS {
        if host == suffix || host.strip_suffix(suffix).is_some_and(|p| p.ends_with('.')) {
            services[svc_len] = name;
            svc_len += 1;
        }
    }
    services[svc_len] = host.as_str();
    svc_len += 1;
    let services = &services[..svc_len];

    let plain = model.split('@').next()?;
    let bare = plain.rsplit('/').next()?;
    let default = format!("{plain}@default");
    let names = [model, plain, bare, &default];

    if let Some(table) = cached.and_then(Value::as_object) {
        for &service in services {
            if let Some(svc_tbl) = table.get(service).and_then(Value::as_object) {
                for name in names {
                    if let Some(levels) = svc_tbl.get(name).and_then(Value::as_str) {
                        if let Some(values) = parse_levels(levels) {
                            return Some(values);
                        }
                    }
                }
            }
        }
    }
    for &service in services {
        for name in names {
            if let Some(levels) = bundled_effort(service, name) {
                if let Some(values) = parse_levels(levels) {
                    return Some(values);
                }
            }
        }
    }
    None
}

/// Bedrock and Vertex do not accept the Responses effort used by Codex Persistent.
pub(crate) fn persistent_provider(cfg: &Object) -> bool {
    let provider = cfg.get("provider").and_then(Value::as_str).unwrap_or(providers::RESPONSES);
    let host = cfg.get("api_base").and_then(Value::as_str).and_then(host);
    provider == providers::RESPONSES
        && !host.is_some_and(|h| {
            h.ends_with(".amazonaws.com")
                || h.ends_with(".amazonaws.com.cn")
                || h == "aiplatform.googleapis.com"
                || h.ends_with("-aiplatform.googleapis.com")
                || h.ends_with(".aiplatform.googleapis.com")
        })
}

/// Codex 0.177.3 advertises Persistent for GPT-6.3 Astra. A service's own effort list takes precedence.
pub(crate) fn offered(cache: &Object, cfg: &Object, model: &str, proxy: bool) -> Vec<&'static str> {
    let base = cfg.get("api_base").and_then(Value::as_str).unwrap_or_default();
    let listed = efforts(cache.get("efforts"), base, model).or_else(|| {
        // CLIProxy lists IDs only. Prefer local overrides, then the routed API's offline metadata.
        if !proxy {
            return None;
        }
        let upstream = match cfg["provider"].as_str() {
            Some(providers::ANTHROPIC) => providers::defaults(providers::ANTHROPIC).0,
            Some(providers::CHAT) => "https://generativelanguage.googleapis.com",
            _ => providers::defaults(providers::RESPONSES).0,
        };
        efforts(cache.get("efforts"), upstream, model)
    });
    let mut levels = listed.unwrap_or_else(|| {
        let mut levels = DEFAULT_EFFORTS.to_vec();
        if base_model(&providers::deployment(model, cfg.get("accounts"))) == "gpt-6.3-astra" {
            levels.push(PERSISTENT);
        }
        levels
    });
    if levels.contains(&PERSISTENT) && !persistent_provider(cfg) {
        levels.retain(|level| *level != PERSISTENT);
    }
    levels
}

/// Prefer the stronger choice on a tie. Persistent is an explicit mode, never a substitute for a level.
pub fn fit_effort(effort: &Value, offered: &[&str]) -> Value {
    const DEFAULT_EFFORT: &str = "high";
    if effort.as_str().is_some_and(|s| offered.contains(&s)) {
        return effort.clone();
    }
    let fallback;
    let effort = if effort == PERSISTENT {
        fallback = Value::String(DEFAULT_EFFORT.into());
        &fallback
    } else {
        effort
    };
    if offered.is_empty() {
        return effort.clone();
    }
    let index = |s: &str| LEVELS.iter().position(|l| *l == s);
    let at = effort.as_str().and_then(index).or_else(|| index(DEFAULT_EFFORT)).unwrap_or(3);
    let best = offered.iter().filter(|&&s| s != "none" && s != PERSISTENT).min_by_key(|s| {
        let i = index(s).unwrap_or(3);
        (at.abs_diff(i), std::cmp::Reverse(i))
    });
    match best {
        Some(level) => json!(level),
        None if offered.contains(&"none") => json!("none"),
        None => effort.clone(),
    }
}

pub fn catalog_updates(catalog: &Value) -> Object {
    let mut updates = build(catalog);
    for (slug, info) in models(catalog) {
        let mut entry = Map::new();
        if let Some(name) = info["name"].as_str().filter(|s| !s.is_empty()) {
            entry.insert("display_name".into(), json!(name));
        }
        if !entry.is_empty() {
            for name in [slug.as_str(), slug.rsplit('/').next().unwrap_or_default()] {
                updates.entry(name).or_insert_with(|| json!({})).as_object_mut().unwrap().extend(entry.clone());
            }
        }
    }
    for (name, price) in catalog_prices(catalog) {
        updates.entry(name).or_insert_with(|| json!({}))["pricing"] = price;
    }
    updates
}

fn catalog_price(cost: &Value, tiers: bool) -> Option<Value> {
    let rate = |k: &str| cost[k].as_f64().filter(|v| v.is_finite()).map(|v| v / 1e6);
    let (input, output) = (rate("input")?, rate("output")?);
    let mut price = json!({"input":util::float(input),"cached_input":util::float(rate("cache_read").unwrap_or(0.0)),
        "cache_write":util::float(rate("cache_write").unwrap_or(input)),"output":util::float(output)});
    // A request over a context size is billed at another rate throughout, as the built-in table has it ("long").
    let steps: Vec<_> = cost["tiers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["tier"]["type"] == "context" && t["tier"]["size"].is_i64())
        .collect();
    if let (true, [step]) = (tiers, &steps[..]) {
        if let Some(long) = catalog_price(step, false) {
            price["long"] = long;
            price["long_above"] = step["tier"]["size"].clone();
        }
    }
    Some(price)
}

/// One price for each model name in the catalog. Hundreds of providers list the same name, resellers at prices of
/// their own: the maker's own listing is the answer (the provider that `canonical_model_id` names), and where the
/// maker lists no such name, the price most providers ask.
fn catalog_prices(catalog: &Value) -> Object {
    let mut offers: Map<String, Value> = Map::new();
    for (provider, entry) in catalog.as_object().into_iter().flatten() {
        for (slug, info) in entry["models"].as_object().into_iter().flatten() {
            let Some(price) = catalog_price(&info["cost"], true) else { continue };
            let canonical = info["canonical_model_id"].as_str().unwrap_or_default();
            let maker = canonical.split('/').next() == Some(provider);
            let short = slug.rsplit('/').next().unwrap_or(slug);
            for name in [slug.as_str(), short].iter().take(if short == slug { 1 } else { 2 }) {
                let list = offers.entry(*name).or_insert_with(|| json!([]));
                list.as_array_mut().unwrap().push(json!([maker, price]));
            }
        }
    }
    offers
        .into_iter()
        .filter_map(|(name, found)| {
            let found = found.as_array()?.clone();
            let own: Vec<_> = found.iter().filter(|o| o[0] == true).collect();
            let asked = if own.is_empty() { found.iter().collect() } else { own };
            // the first of those asked most
            let count = |o: &Value| asked.iter().filter(|x| x[1] == o[1]).count();
            let mut best = *asked.first()?;
            for offer in &asked {
                if count(offer) > count(best) {
                    best = offer;
                }
            }
            Some((name, best[1].clone()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fields_and_aliases_are_bounded_and_deterministic() {
        let known = build(&json!({"one":{"models":{
            "a/b":{"modalities":{"input":["text","audio","audio"]},"limit":{"context":5000}},
            "b":{"limit":{"context":9999,"output":-4},"reasoning":false},
            "c/d":{"limit":{"context":2000},"modalities":{"input":["text","image"]}},
            "fake":{"limit":{"context":100_000_001},"extra":"private"}
        }},"two":{"models":{"c/d":{"limit":{"context":4000},"modalities":{"input":["text"]}}}}}));
        assert_eq!(known["b"], json!({"context_window":9999,"reasoning":false}));
        assert_eq!(known["a/b"]["input_modalities"], json!(["audio", "text"]));
        assert_eq!(known["d"], json!({"context_window":2000,"input_modalities":["text"]}));
        assert!(!known.contains_key("fake"));
    }
    #[test]
    fn distinguish_fixed_unknown_switchable_and_listed_efforts() {
        assert_eq!(effort_levels(&json!([])).as_deref(), Some(""));
        assert_eq!(effort_levels(&json!([{"type":"budget"}])), None);
        assert_eq!(effort_levels(&json!([{"type":"toggle"}])).as_deref(), Some("none high"));
        let cache = json!({"openai":{"model":"low high","fixed":"","wrong":"unsupported"},
            "api.openai.com":{"model":"max"}});
        let base = "https://api.openai.com/v1";
        assert_eq!(efforts(Some(&cache), base, "org/model@version").unwrap(), ["low", "high"]);
        assert!(efforts(Some(&cache), base, "fixed").unwrap().is_empty());
        assert_eq!(efforts(Some(&cache), base, "wrong"), None);
        assert_eq!(efforts(Some(&cache), "https://unrelated-openai.com/v1", "model"), None);
        assert_eq!(fit_effort(&json!("medium"), &["low", "high"]), "high");
        assert_eq!(fit_effort(&json!("low"), &["none", "high"]), "high");
        assert_eq!(fit_effort(&json!("none"), &["none", "high"]), "none");
        assert_eq!(fit_effort(&json!("high"), &[]), "high");
    }
    #[test]
    fn bundled_models_are_usable_offline() {
        assert!(BUNDLED_MODELS.len() > 1000);
        assert!(!lookup("gpt-5").is_empty());
        assert!(efforts(None, "https://api.openai.com/v1", "gpt-5").is_some());
        // Verify compile-time generated tables match assets/model-metadata.json exactly.
        let raw: Value = serde_json::from_str(include_str!("../assets/model-metadata.json")).unwrap();
        for (model, val) in raw["models"].as_object().unwrap() {
            assert_eq!(lookup(model), clean(val), "model mismatch: {model}");
        }
        for (svc, tbl) in raw["efforts"].as_object().unwrap() {
            for (model, val) in tbl.as_object().unwrap() {
                assert_eq!(bundled_effort(svc, model), val.as_str(), "effort mismatch: {svc}/{model}");
            }
        }
    }

    #[test]
    fn persistent_follows_the_responses_deployment_and_connection() {
        let mut cfg = json!({"provider":"openai-responses", "accounts":{"team-":"work"}});
        let available = |cfg: &Value| {
            offered(&Object::new(), cfg.as_object().unwrap(), "team-gpt-6.3-astra", false).contains(&PERSISTENT)
        };
        assert!(available(&cfg));
        for host in [
            "bedrock-runtime.eu-west-1.amazonaws.com",
            "aiplatform.googleapis.com",
            "us-central1-aiplatform.googleapis.com",
        ] {
            cfg["api_base"] = json!(format!("https://{host}/v1"));
            assert!(!available(&cfg), "{host}");
        }
    }

    #[test]
    fn a_price_is_the_makers_own_or_the_most_common_one() {
        let cost = |n: f64| json!({"input": n, "output": n});
        let catalog = json!({
            "reseller": {"models": {"x": {"cost": cost(1.0)},
                "m": {"cost": cost(9.0), "canonical_model_id": "maker/m"}}},
            "maker": {"models": {"m": {"cost": {"input": 2, "output": 4,
                "tiers": [{"tier": {"type": "context", "size": 200000}, "input": 4, "output": 8}]},
                "canonical_model_id": "maker/m"}}},
            "a": {"models": {"org/x": {"cost": cost(3.0)}}},
            "b": {"models": {"x": {"cost": cost(3.0)}}},
        });
        let prices = catalog_prices(&catalog);
        assert_eq!(prices["m"]["input"], 2e-6);
        assert_eq!((&prices["m"]["long"]["input"], &prices["m"]["long_above"]), (&json!(4e-6), &json!(200000)));
        assert_eq!((&prices["x"]["input"], &prices["org/x"]["input"]), (&json!(3e-6), &json!(3e-6)));
    }

    #[test]
    fn persistent_is_never_chosen_to_fit_another_effort() {
        assert_eq!(fit_effort(&json!("max"), &["low", "high", PERSISTENT]), "high");
        assert_eq!(fit_effort(&json!(PERSISTENT), &["low", PERSISTENT]), PERSISTENT);
        assert_eq!(fit_effort(&json!(PERSISTENT), DEFAULT_EFFORTS), "high");
        assert_eq!(fit_effort(&json!(PERSISTENT), &[]), "high");
        assert_eq!(fit_effort(&json!("low"), &[PERSISTENT]), "low");
    }
}
