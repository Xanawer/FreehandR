//! Translate syntax scopes to Freehand's terminal roles. Keep the original bytes in every run so
//! highlighting never affects line wrapping or a copy from the log.
use crate::rich::{seg, Line};
use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};
use two_face::re_exports::syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

// A scope can be nested inside a more important one, e.g. punctuation inside a string.
// Earlier entries take precedence. Keep color names out of the parser so theme changes redraw old replies.
static ROLES: LazyLock<Vec<(Scope, &'static str)>> = LazyLock::new(|| {
    [
        ("markup.inserted", "syntax.add"),
        ("markup.deleted", "syntax.del"),
        ("meta.diff.header.from-file", "syntax.del"),
        ("meta.diff.header.to-file", "syntax.add"),
        ("meta.diff.range", "accent"),
        ("comment", "italic dim"),
        ("meta.mapping.key.json", "accent"),
        ("meta.group.expansion.parameter.shell", ""),
        ("entity.name.tag.toml", ""),
        ("entity.name.tag", "accent"),
        ("entity.other.attribute-name", "code"),
        ("string.unquoted.plain", ""),
        ("string", "syntax.str"),
        ("storage.type.string", "syntax.str"),
        ("source.yaml", ""),
        ("constant.numeric", "syntax.num"),
        ("constant.language", "syntax.num"),
        ("support.macro", "code"),
        ("meta.annotation.python", "code"),
        ("entity.name.class", "code"),
        ("entity.name.function.js", ""),
        ("entity.name.function.go", ""),
        ("entity.name.function", "code"),
        ("keyword.operator.logical.python", "accent"),
        ("keyword.operator", ""),
        ("keyword", "accent"),
        ("storage", "accent"),
        ("support.type.primitive", "accent"),
        ("invalid.illegal", "err"),
    ]
    .into_iter()
    .map(|(prefix, role)| (Scope::new(prefix).unwrap(), role))
    .collect()
});

static PARAM: LazyLock<Scope> = LazyLock::new(|| Scope::new("variable.parameter").unwrap());

// Process-wide caches so worker threads spawned per turn reuse warm tables instead of starting empty.
static SCOPE_CACHE: LazyLock<RwLock<HashMap<Scope, (u8, bool)>>> = LazyLock::new(RwLock::default);
static TOKEN_CACHE: LazyLock<RwLock<HashMap<String, Option<&'static SyntaxReference>>>> =
    LazyLock::new(RwLock::default);
type HighlightKey = (String, u64, usize, u64);
static HIGHLIGHT_CACHE: LazyLock<RwLock<HashMap<HighlightKey, Option<Line>>>> = LazyLock::new(RwLock::default);

/// Pre-warm the bundled syntax definitions on a background thread so the first code block doesn't stall.
pub(crate) fn warm() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("freehand-syntax-warm".into()).spawn(|| {
            let _ = &*SYNTAXES;
            let _ = &*ROLES;
            let _ = &*PARAM;
        });
    });
}

fn compute_scope_info(scope: Scope) -> (u8, bool) {
    let idx = ROLES.iter().position(|(prefix, _)| prefix.is_prefix_of(scope)).map_or(u8::MAX, |i| i as u8);
    (idx, PARAM.is_prefix_of(scope))
}

fn scope_info(shared: &HashMap<Scope, (u8, bool)>, local: &mut HashMap<Scope, (u8, bool)>, scope: Scope) -> (u8, bool) {
    if let Some(&info) = shared.get(&scope).or_else(|| local.get(&scope)) {
        return info;
    }
    let info = compute_scope_info(scope);
    local.insert(scope, info);
    info
}

fn code_cache_key(token: &str, code: &str) -> HighlightKey {
    use std::hash::{Hash, Hasher};
    let mut h1 = std::collections::hash_map::DefaultHasher::new();
    code.hash(&mut h1);
    let mut h2 = std::collections::hash_map::DefaultHasher::new();
    code.len().hash(&mut h2);
    code.as_bytes().get(..64).hash(&mut h2);
    code.as_bytes().get(code.len().saturating_sub(64)..).hash(&mut h2);
    (token.to_owned(), h1.finish(), code.len(), h2.finish())
}

fn find_syntax(token: &str) -> Option<&'static SyntaxReference> {
    if let Some(&cached) = TOKEN_CACHE.read().unwrap_or_else(|e| e.into_inner()).get(token) {
        return cached;
    }
    let found = SYNTAXES.find_syntax_by_token(token);
    TOKEN_CACHE.write().unwrap_or_else(|e| e.into_inner()).insert(token.to_owned(), found);
    found
}

fn append(out: &mut Line, base_style: &'static str, has_param: bool, text: &str) {
    if text.is_empty() {
        return;
    }
    let style = if has_param && matches!(text.trim(), "self" | "cls") { "italic" } else { base_style };
    match out.last_mut() {
        Some(last) if last.style == style => last.text.push_str(text),
        _ => out.push(seg(text, style)),
    }
}

pub(super) fn highlight(lang: &str, code: &str) -> Option<Line> {
    // Generated data and minified files must stay readable without spending a turn parsing a single line.
    if code.len() > 128 * 1024 || code.lines().any(|s| s.len() > 4096) {
        return None;
    }
    let token = match lang {
        "shell" | "zsh" => "sh",
        "python3" => "py",
        "patch" => "diff",
        other => other,
    };
    let key = code_cache_key(token, code);
    if let Some(hit) = HIGHLIGHT_CACHE.read().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return hit.clone();
    }
    let syntax = find_syntax(token)?;
    let mut parser = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    // Running prefix (min role index, any variable.parameter) at each stack depth: O(1) push/pop.
    let mut prefix: Vec<(u8, bool)> = Vec::with_capacity(32);
    let mut out = vec![];
    let mut state = ("", false);
    let mut new_scopes = HashMap::new();
    let result = {
        let shared = SCOPE_CACHE.read().unwrap_or_else(|e| e.into_inner());
        let mut ok = true;
        for line in code.split_inclusive('\n') {
            let mut start = 0;
            let Ok(ops) = parser.parse_line(line, &SYNTAXES) else {
                ok = false;
                break;
            };
            for (at, op) in ops {
                let Some(slice) = line.get(start..at) else {
                    ok = false;
                    break;
                };
                append(&mut out, state.0, state.1, slice);
                let prev_len = stack.len();
                if stack.apply(&op).is_err() || stack.len() > 96 {
                    // Avoid pathological work on deeply nested generated code.
                    ok = false;
                    break;
                }
                let new_len = stack.len();
                if new_len < prefix.len() {
                    prefix.truncate(new_len);
                } else if new_len > prev_len {
                    for &s in &stack.scopes[prev_len..new_len] {
                        let (idx, param) = scope_info(&shared, &mut new_scopes, s);
                        let (prev_best, prev_param) = prefix.last().copied().unwrap_or((u8::MAX, false));
                        prefix.push((prev_best.min(idx), prev_param | param));
                    }
                } else if new_len > 0 && new_len == prev_len {
                    // Clear/replace op could alter scopes in-place; recompute prefix safely.
                    prefix.clear();
                    for &s in &stack.scopes {
                        let (idx, param) = scope_info(&shared, &mut new_scopes, s);
                        let (prev_best, prev_param) = prefix.last().copied().unwrap_or((u8::MAX, false));
                        prefix.push((prev_best.min(idx), prev_param | param));
                    }
                }
                let (best, has_param) = prefix.last().copied().unwrap_or((u8::MAX, false));
                state = (if best == u8::MAX { "" } else { ROLES[best as usize].1 }, has_param);
                start = at;
            }
            if !ok {
                break;
            }
            let Some(tail) = line.get(start..) else {
                ok = false;
                break;
            };
            append(&mut out, state.0, state.1, tail);
        }
        ok.then_some(out)
    };
    if !new_scopes.is_empty() {
        SCOPE_CACHE.write().unwrap_or_else(|e| e.into_inner()).extend(new_scopes);
    }
    if let Ok(mut cache) = HIGHLIGHT_CACHE.write() {
        if cache.len() >= 256 {
            cache.clear();
        }
        cache.insert(key, result.clone());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rich::plain;

    #[test]
    fn syntax_state_survives_multiline_comments_and_incomplete_code() {
        let code = "/* first\n\t第二行 */\nlet s = \"🍐";
        let runs = highlight("rs", code).unwrap();
        assert_eq!(plain(&runs), code);
        assert_eq!(runs[0].text, "/* first\n\t第二行 */");
        assert_eq!(runs[0].style, "italic dim");
        assert_eq!(runs.last().unwrap().style, "syntax.str");
    }

    #[test]
    fn common_fence_aliases_use_the_same_styles() {
        for (lang, alias, code) in [
            ("python", "python3", "return 2"),
            ("bash", "shell", "# title\necho 'message'"),
            ("diff", "patch", "-old\n+new"),
        ] {
            let expected = highlight(lang, code).unwrap();
            assert!(expected.iter().any(|s| !s.style.is_empty()));
            assert_eq!(highlight(alias, code).unwrap(), expected);
        }
    }

    #[test]
    fn unknown_and_oversized_code_fall_back_to_plain_text() {
        assert!(highlight("no-such-language", "fn main() {}").is_none());
        assert!(highlight("js", &"x".repeat(4097)).is_none());
        assert!(highlight("rs", &"x\n".repeat(65537)).is_none());
        assert!(highlight("json", &"[".repeat(200)).is_none());
    }
}
