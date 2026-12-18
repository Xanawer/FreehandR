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

// Map each syntect Scope to (lowest matching index in ROLES or u8::MAX, is variable.parameter).
// Process-wide so worker threads spawned per turn reuse warm caches instead of starting empty.
static SCOPE_CACHE: LazyLock<RwLock<HashMap<Scope, (u8, bool)>>> = LazyLock::new(RwLock::default);
static TOKEN_CACHE: LazyLock<RwLock<HashMap<String, Option<&'static SyntaxReference>>>> =
    LazyLock::new(RwLock::default);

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

fn stack_state(
    shared: &HashMap<Scope, (u8, bool)>,
    local: &mut HashMap<Scope, (u8, bool)>,
    stack: &ScopeStack,
) -> (&'static str, bool) {
    let mut best = u8::MAX;
    let mut has_param = false;
    for &s in &stack.scopes {
        let (idx, param) = scope_info(shared, local, s);
        if idx < best {
            best = idx;
        }
        has_param |= param;
    }
    let style = if best == u8::MAX { "" } else { ROLES[best as usize].1 };
    (style, has_param)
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
    let syntax = find_syntax(token)?;
    let mut parser = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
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
                if stack.apply(&op).is_err() || stack.len() > 96 {
                    // Every span scans the active scopes. Avoid quadratic work on deeply nested generated code.
                    ok = false;
                    break;
                }
                state = stack_state(&shared, &mut new_scopes, &stack);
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
