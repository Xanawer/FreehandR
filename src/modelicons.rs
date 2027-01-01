//! A model's name as the window shows it: "GPT-6.1 Sol" for gpt-6.1-sol, and the brand icon before it.
//!
//! `label` is the Python page's `modelLabel` (web/app.js); `icon_for` is `modelicons.icon_for`, reading the same
//! bundled index (assets/model-icons.json, from models.dev and the LobeHub icon set, under assets/model-icons.LICENSE).

use regex::Regex;
use std::sync::OnceLock;

include!(concat!(env!("OUT_DIR"), "/bundled_icons.rs"));

const FAMILIES: &[&str] = &["claude", "gpt", "gemini", "deepseek", "qwen", "kimi", "grok", "llama", "mistral", "glm"];

fn has_icon(name: &str) -> bool {
    ICONS.binary_search(&name).is_ok()
}

fn has_head(name: &str) -> bool {
    HEADS.binary_search(&name).is_ok()
}

fn map_get(table: &'static [(&'static str, &'static str)], key: &str) -> Option<&'static str> {
    table.binary_search_by_key(&key, |&(k, _)| k).ok().map(|i| table[i].1)
}

/// Where the model's own name starts in a gateway's id: "acme-dev-anthropic-claude-opus" at "claude". The page's
/// regular expression has a lookahead (the family is followed by "-", ".", a digit or the end), done here by hand.
fn family_start(name: &str) -> Option<usize> {
    let lower = name.to_ascii_lowercase();
    let b = lower.as_bytes();
    let follows = |end: usize| end == b.len() || b[end] == b'-' || b[end] == b'.' || b[end].is_ascii_digit();
    for i in 0..b.len() {
        if !lower.is_char_boundary(i) {
            continue;
        }
        for f in FAMILIES {
            if lower[i..].starts_with(f) && follows(i + f.len()) {
                return Some(i);
            }
        }
        // the page's `o\d`: o3, o4-mini
        if b[i] == b'o' && i + 1 < b.len() && b[i + 1].is_ascii_digit() && follows(i + 2) {
            return Some(i);
        }
    }
    None
}

fn re(pattern: &'static str, cell: &'static OnceLock<Regex>) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

/// A model's name as people say it: "claude-opus-5-5" is "Claude Opus 5.5"; a gateway's prefix and a date go.
pub fn label(id: &str) -> String {
    use std::collections::HashMap;
    use std::sync::{LazyLock, RwLock};
    static CACHE: LazyLock<RwLock<HashMap<String, String>>> = LazyLock::new(RwLock::default);
    if let Some(hit) = CACHE.read().unwrap_or_else(|e| e.into_inner()).get(id) {
        return hit.clone();
    }
    let text = compute_label(id);
    if let Ok(mut guard) = CACHE.write() {
        if guard.len() >= 2048 {
            guard.clear();
        }
        guard.insert(id.to_owned(), text.clone());
    }
    text
}

fn compute_label(id: &str) -> String {
    static DATE: OnceLock<Regex> = OnceLock::new();
    static TAIL: OnceLock<Regex> = OnceLock::new();
    static O: OnceLock<Regex> = OnceLock::new();
    let o = re(r"(?i)^o\d", &O);
    let mut name = id.rsplit('/').next().unwrap_or("").to_string();
    if o.is_match(&name) {
        return name;
    }
    if let Some(i) = family_start(&name) {
        name = name[i..].to_string();
    }
    name = re(r"(?i)-(\d{8}|\d{4}-\d{2}-\d{2}|latest|preview)$", &DATE).replace(&name, "").into_owned();
    let tail = re(r"(^|\D)\d{1,2}$", &TAIL);
    let mut out: Vec<String> = vec![];
    for word in name.split('-').filter(|w| !w.is_empty()) {
        let short_number = word.len() <= 2 && word.chars().all(|c| c.is_ascii_digit());
        match out.last_mut() {
            Some(prev) if short_number && tail.is_match(prev) && !prev.eq_ignore_ascii_case("gpt") => {
                prev.push('.');
                prev.push_str(word);
            }
            _ => out.push(word.to_string()),
        }
    }
    let brand = |w: &str| match w.to_lowercase().as_str() {
        "gpt" => Some("GPT"),
        "glm" => Some("GLM"),
        "deepseek" => Some("DeepSeek"),
        "qwen" => Some("Qwen"),
        _ => None,
    };
    let words: Vec<String> = out
        .iter()
        .enumerate()
        .map(|(i, w)| {
            if i == 0 && o.is_match(w) {
                w.to_lowercase()
            } else if let (0, Some(b)) = (i, brand(w)) {
                b.to_string()
            } else if i > 0 && out[i - 1].eq_ignore_ascii_case("gpt") && w.starts_with(|c: char| c.is_ascii_digit()) {
                w.clone()
            } else {
                let mut c = w.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            }
        })
        .collect();
    let mut text = words.join(" ");
    if text.starts_with("GPT ") && text[4..].starts_with(|c: char| c.is_ascii_digit()) {
        text.replace_range(3..4, "-");
    }
    if text.is_empty() {
        id.to_string()
    } else {
        text
    }
}

/// "Claude-Opus-4.5" and "claude_opus_4_5" are one name.
fn norm(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut need_dash = false;
    for c in name.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if need_dash && !out.is_empty() {
                out.push('-');
            }
            need_dash = false;
            out.push(c);
        } else {
            need_dash = true;
        }
    }
    out
}

fn strip_digits(w: &str) -> &str {
    w.trim_end_matches(|c: char| c.is_ascii_digit())
}

/// A model's own name, without the date, a "latest" or the ":free" a service adds.
fn base(name: &str) -> String {
    static DATED: OnceLock<Regex> = OnceLock::new();
    let dated = re(r"-(\d{8}|\d{4}-\d{2}-\d{2}|\d{4}|latest|preview|free|thinking|exp)$", &DATED);
    let last = name.rsplit('/').next().unwrap_or("");
    let mut n = norm(last.split(':').next().unwrap_or("").trim_start_matches('~'));
    while dated.is_match(&n) {
        n = dated.replace(&n, "").into_owned();
    }
    n
}

fn has_letters(w: &str, n: usize) -> bool {
    let mut run = 0;
    for c in w.chars() {
        run = if c.is_ascii_lowercase() { run + 1 } else { 0 };
        if run >= n {
            return true;
        }
    }
    false
}

/// The icon of a family or maker word: "qwen3" is qwen, "x-ai" xai; *loose* also takes an icon named after it.
fn brand(word: &str, loose: bool) -> String {
    let word = norm(word);
    let no_dash = word.replace('-', "");
    let base_tries = [word.as_str(), strip_digits(&word), no_dash.as_str(), word.split('-').next().unwrap_or("")];
    let mut tries: [&str; 8] = [""; 8];
    let mut len = 0;
    for t in base_tries {
        if !t.is_empty() && !tries[..len].contains(&t) {
            tries[len] = t;
            len += 1;
        }
    }
    let base_len = len;
    for i in 0..base_len {
        let t = tries[i];
        if t.ends_with("ai") && t.len() > 4 {
            let s = &t[..t.len() - 2];
            if !s.is_empty() && !tries[..len].contains(&s) {
                tries[len] = s;
                len += 1;
            }
        }
    }
    let mut colored = String::with_capacity(word.len() + 6);
    for &t in &tries[..len] {
        colored.clear();
        colored.push_str(t);
        colored.push_str("-color");
        if has_icon(&colored) {
            return colored;
        }
        if has_icon(t) {
            return t.to_string();
        }
    }
    if loose && word.len() >= 4 {
        let start = ICONS.partition_point(|&i| i < no_dash.as_str());
        let mut first_match: Option<&str> = None;
        for &i in &ICONS[start..] {
            if !i.starts_with(no_dash.as_str()) {
                break;
            }
            if i.ends_with("-color") {
                return i.to_string();
            }
            if first_match.is_none() {
                first_match = Some(i);
            }
        }
        if let Some(i) = first_match {
            return i.to_string();
        }
    }
    String::new()
}

/// The icon's name for a model's name, or "" when neither source knows it.
pub fn icon_for(model: &str) -> String {
    if ICONS.is_empty() || model.is_empty() {
        return String::new();
    }
    use std::collections::HashMap;
    use std::sync::{LazyLock, RwLock};
    static CACHE: LazyLock<RwLock<HashMap<String, &'static str>>> = LazyLock::new(RwLock::default);
    if let Some(&hit) = CACHE.read().unwrap_or_else(|e| e.into_inner()).get(model) {
        return hit.to_owned();
    }
    let found = icon_for_uncached(model);
    let interned = ICONS.binary_search(&found.as_str()).ok().map_or("", |i| ICONS[i]);
    if let Ok(mut map) = CACHE.write() {
        if map.len() >= 2048 {
            map.clear();
        }
        map.insert(model.to_owned(), interned);
    }
    interned.to_owned()
}

fn icon_for_uncached(model: &str) -> String {
    let parts: Vec<&str> = model.split('/').collect();
    let hints: Vec<String> = parts[..parts.len() - 1].iter().map(|p| norm(p)).collect();
    let b = base(model);
    let words: Vec<&str> = b.split('-').collect();
    let mut found: Option<(usize, &str, &str)> = None;
    let mut key = String::with_capacity(b.len());
    for i in 0..words.len() {
        key.clear();
        for (k, w) in words[i..].iter().enumerate() {
            if k > 0 {
                key.push('-');
            }
            key.push_str(w);
        }
        if let Some(maker) = map_get(MODELS, &key) {
            found = Some((i, maker, map_get(FAMILY_OF, &key).unwrap_or("")));
            break;
        }
        let top = words.len().min(i + 3);
        for j in (i + 1..=top).rev() {
            key.clear();
            for (k, w) in words[i..j].iter().enumerate() {
                if k > 0 {
                    key.push('-');
                }
                key.push_str(w);
            }
            if let Some(maker) = map_get(FAMILIES_MAP, &key) {
                let fam = FAMILIES_MAP[FAMILIES_MAP.binary_search_by_key(&key.as_str(), |&(k, _)| k).unwrap()].0;
                found = Some((i, maker, fam));
                break;
            }
        }
        if found.is_some() {
            break;
        }
    }
    let named: Vec<&str> = words.iter().copied().filter(|w| has_head(strip_digits(w))).collect();
    let Some((at, maker, family)) = found else {
        for w in named.iter().chain(words.iter()) {
            if has_letters(w, 3) {
                let got = brand(w, false);
                if !got.is_empty() {
                    return got;
                }
            }
        }
        return hints.iter().map(|h| brand(h, false)).find(|g| !g.is_empty()).unwrap_or_default();
    };
    let family_head = family.split('-').next().unwrap_or("");
    let family_maker = map_get(FAMILIES_MAP, family).unwrap_or("");
    let mut tries: Vec<(&str, bool)> = Vec::with_capacity(4 + named.len() + hints.len());
    tries.push((words[at], false));
    tries.extend(named.iter().map(|&w| (w, false)));
    tries.push((family_head, false));
    tries.push((family_maker, true));
    tries.push((maker, true));
    tries.extend(hints.iter().map(|h| (h.as_str(), true)));
    for (word, loose) in tries {
        if !word.is_empty() && has_letters(word, 2) {
            let got = brand(word, loose);
            if !got.is_empty() {
                return got;
            }
        }
    }
    String::new()
}

/// The bundled SVG of an icon. A name ending in "-color" keeps its colours; the others take the text's colour.
pub fn svg(slug: &str) -> Option<&'static str> {
    map_get(SVGS, slug)
}

#[cfg(test)]
mod tests {
    use super::*;

    // expected values: the Python page's modelLabel, run with node on these ids
    #[test]
    fn labels_match_the_python_page() {
        let cases = [
            ("gpt-6.1-sol", "GPT-6.1 Sol"),
            ("claude-opus-5-5", "Claude Opus 5.5"),
            ("claude-opus-4-1-20250805", "Claude Opus 4.1"),
            ("o3", "o3"),
            ("o4-mini", "o4-mini"),
            ("anthropic/claude-sonnet-4.5", "Claude Sonnet 4.5"),
            ("acme-dev-anthropic-claude-opus-5-5", "Claude Opus 5.5"),
            ("gemini-2.5-pro-preview", "Gemini 2.5 Pro"),
            ("deepseek-v3.1", "DeepSeek V3.1"),
            ("qwen3-coder-480b", "Qwen3 Coder 480b"),
            ("kimi-k2-0905", "Kimi K2 0905"),
            ("glm-4.6", "GLM 4.6"),
            ("llama-3.3-70b-versatile", "Llama 3.3 70b Versatile"),
            ("gpt-5-codex", "GPT-5 Codex"),
            ("grok-4-latest", "Grok 4"),
            ("mistral-large-2411", "Mistral Large 2411"),
            ("my-custom-model", "My Custom Model"),
            ("", ""),
        ];
        for (id, want) in cases {
            assert_eq!(label(id), want, "{id}");
        }
    }

    // expected values: Python's modelicons.icon_for on the same bundled index
    #[test]
    fn icons_match_the_python_lookup() {
        let cases = [
            ("gpt-6.1-sol", "openai"),
            ("claude-opus-5-5", "claude-color"),
            ("o3", "openai"),
            ("anthropic/claude-sonnet-4.5", "claude-color"),
            ("acme-dev-anthropic-claude-opus-5-5", "claude-color"),
            ("gemini-2.5-pro-preview", "gemini-color"),
            ("deepseek-v3.1", "deepseek-color"),
            ("qwen3-coder-480b", "qwen-color"),
            ("kimi-k2-0905", "kimi-color"),
            ("glm-4.6", "zai"),
            ("groq/llama-3.3-70b-versatile", "meta-color"),
            ("x-ai/grok-4", "grok"),
            ("mistralai/mistral-large-2411", "mistral-color"),
            ("my-custom-model", ""),
            ("", ""),
            ("openrouter/meta-llama/llama-4-maverick:free", "meta-color"),
        ];
        for (id, want) in cases {
            assert_eq!(icon_for(id), want, "{id}");
        }
        assert!(svg("openai").is_some_and(|s| s.contains("<svg")));
    }
}
