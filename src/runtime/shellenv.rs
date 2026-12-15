//! The environment bash commands get (`shell_environment_policy`).
//!
//! Freehand does not sandbox commands, so this is not a security boundary; it keeps API keys and tokens out of
//! commands for people who ask for that, so the model does not see them in a command's output by accident.

use serde_json::Value;
use std::collections::BTreeMap;

pub const CORE_ENV: &[&str] = &[
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TERM",
    "TMPDIR",
    "USER",
    "TZ",
    "FREEHAND_HOME",
    "FREEHAND_SESSION",
];
pub const DEFAULT_ENV_EXCLUDES: &[&str] = &["*KEY*", "*SECRET*", "*TOKEN*"];

/// `fnmatch.fnmatchcase`: `*`, `?`, `[seq]` and `[!seq]`. Iterative O(N*M) matcher with ASCII zero-alloc fast path.
pub fn fnmatch(name: &str, pat: &str) -> bool {
    if name.is_ascii() && pat.is_ascii() {
        return fnmatch_bytes(name.as_bytes(), pat.as_bytes());
    }
    let n: Vec<char> = name.chars().collect();
    let p: Vec<char> = pat.chars().collect();
    fnmatch_slice(&n, &p)
}

fn fnmatch_bytes(n: &[u8], p: &[u8]) -> bool {
    let (mut ni, mut pi) = (0usize, 0usize);
    let (mut star_p, mut star_n) = (None, 0usize);
    while ni < n.len() {
        if pi < p.len() {
            match p[pi] {
                b'*' => {
                    star_p = Some(pi);
                    star_n = ni;
                    pi += 1;
                    continue;
                }
                b'?' => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                b'[' => {
                    if let Some(rel) = p.get(pi + 2..).and_then(|s| s.iter().position(|&c| c == b']')) {
                        let end = pi + 2 + rel;
                        let (neg, set) =
                            if p[pi + 1] == b'!' { (true, &p[pi + 2..end]) } else { (false, &p[pi + 1..end]) };
                        let mut hit = false;
                        let mut k = 0;
                        while k < set.len() {
                            if k + 2 < set.len() && set[k + 1] == b'-' {
                                hit |= set[k] <= n[ni] && n[ni] <= set[k + 2];
                                k += 3;
                            } else {
                                hit |= set[k] == n[ni];
                                k += 1;
                            }
                        }
                        if hit != neg {
                            ni += 1;
                            pi = end + 1;
                            continue;
                        }
                    } else if n[ni] == b'[' {
                        ni += 1;
                        pi += 1;
                        continue;
                    }
                }
                c if n[ni] == c => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_p {
            star_n += 1;
            ni = star_n;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn fnmatch_slice(n: &[char], p: &[char]) -> bool {
    let (mut ni, mut pi) = (0usize, 0usize);
    let (mut star_p, mut star_n) = (None, 0usize);
    while ni < n.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star_p = Some(pi);
                    star_n = ni;
                    pi += 1;
                    continue;
                }
                '?' => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                '[' => {
                    if let Some(rel) = p.get(pi + 2..).and_then(|s| s.iter().position(|&c| c == ']')) {
                        let end = pi + 2 + rel;
                        let (neg, set) =
                            if p[pi + 1] == '!' { (true, &p[pi + 2..end]) } else { (false, &p[pi + 1..end]) };
                        let mut hit = false;
                        let mut k = 0;
                        while k < set.len() {
                            if k + 2 < set.len() && set[k + 1] == '-' {
                                hit |= set[k] <= n[ni] && n[ni] <= set[k + 2];
                                k += 3;
                            } else {
                                hit |= set[k] == n[ni];
                                k += 1;
                            }
                        }
                        if hit != neg {
                            ni += 1;
                            pi = end + 1;
                            continue;
                        }
                    } else if n[ni] == '[' {
                        ni += 1;
                        pi += 1;
                        continue;
                    }
                }
                c if n[ni] == c => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_p {
            star_n += 1;
            ni = star_n;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

/// Subprocess environment filtering according to `shell_environment_policy`. Defaults to inherit "all" with
/// ignore_default_excludes true; ignore_default_excludes false drops variables matching *KEY*, *SECRET*, *TOKEN*.
pub fn filter_env(env: &BTreeMap<String, String>, policy: Option<&Value>) -> BTreeMap<String, String> {
    let policy = match policy.and_then(Value::as_object) {
        Some(p) if !p.is_empty() => p,
        _ => return env.clone(),
    };
    let inherit = policy.get("inherit").and_then(Value::as_str).unwrap_or("all").to_lowercase();
    let mut out: BTreeMap<String, String> = match inherit.as_str() {
        "none" => BTreeMap::new(),
        "core" => {
            env.iter().filter(|(k, _)| CORE_ENV.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()
        }
        _ => env.clone(),
    };
    let ignore_defaults = policy.get("ignore_default_excludes").cloned().unwrap_or(Value::Bool(true));
    let mut excludes: Vec<String> = if ignore_defaults == Value::Bool(false) {
        DEFAULT_ENV_EXCLUDES.iter().map(|s| s.to_string()).collect()
    } else {
        vec![]
    };
    excludes.extend(strings(policy.get("exclude")));
    if !excludes.is_empty() {
        let pats: Vec<String> = excludes.iter().map(|p| p.to_uppercase()).collect();
        out.retain(|k, _| !pats.iter().any(|p| fnmatch(&k.to_uppercase(), p)));
    }
    let only: Vec<String> = strings(policy.get("include_only")).iter().map(|p| p.to_uppercase()).collect();
    if !only.is_empty() {
        out.retain(|k, _| only.iter().any(|p| fnmatch(&k.to_uppercase(), p)));
    }
    if let Some(set) = policy.get("set").and_then(Value::as_object) {
        for (k, v) in set {
            match v {
                Value::Null => {}
                Value::String(s) => {
                    out.insert(k.clone(), s.clone());
                }
                other => {
                    // str() of a JSON value in Python: True, 1, 1.5
                    let text = match other {
                        Value::Bool(true) => "True".to_string(),
                        Value::Bool(false) => "False".to_string(),
                        Value::Number(n) if n.is_f64() => crate::pyjson::float_repr(n.as_f64().unwrap_or(0.0)),
                        o => o.to_string(),
                    };
                    out.insert(k.clone(), text);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env() -> BTreeMap<String, String> {
        [("PATH", "/bin"), ("HOME", "/h"), ("OPENAI_API_KEY", "k"), ("GH_TOKEN", "t"), ("EDITOR", "vi")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn no_policy_inherits_everything() {
        assert_eq!(filter_env(&env(), None), env());
        assert_eq!(filter_env(&env(), Some(&json!({}))), env());
    }

    #[test]
    fn default_excludes_only_when_asked() {
        let out = filter_env(&env(), Some(&json!({"ignore_default_excludes": false})));
        assert!(!out.contains_key("OPENAI_API_KEY") && !out.contains_key("GH_TOKEN"));
        assert!(out.contains_key("EDITOR"));
    }

    #[test]
    fn core_include_only_and_set() {
        let out = filter_env(&env(), Some(&json!({"inherit": "core", "set": {"X": 1, "Y": null}})));
        assert_eq!(out.keys().cloned().collect::<Vec<_>>(), vec!["HOME", "PATH", "X"]);
        assert_eq!(out["X"], "1");
        let out = filter_env(&env(), Some(&json!({"include_only": ["p*"]})));
        assert_eq!(out.keys().cloned().collect::<Vec<_>>(), vec!["PATH"]);
    }

    #[test]
    fn fnmatch_classes() {
        assert!(fnmatch("ABC", "A[B-C]C"));
        assert!(!fnmatch("ABC", "A[!B]C"));
        assert!(fnmatch("A_KEY_B", "*KEY*"));
        assert!(fnmatch("AX", "A?"));
    }
}
