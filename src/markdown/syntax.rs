//! Translate syntax scopes to Freehand's terminal roles. Keep the original bytes in every run so
//! highlighting never affects line wrapping or a copy from the log.
use crate::rich::{seg, Line};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::LazyLock;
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

thread_local! {
    // Map each syntect Scope to (lowest matching index in ROLES or u8::MAX, is variable.parameter).
    static SCOPE_CACHE: RefCell<HashMap<Scope, (u8, bool)>> = RefCell::new(HashMap::new());
    static TOKEN_CACHE: RefCell<HashMap<String, Option<usize>>> = RefCell::new(HashMap::new());
}

fn scope_info(cache: &mut HashMap<Scope, (u8, bool)>, scope: Scope) -> (u8, bool) {
    if let Some(&info) = cache.get(&scope) {
        return info;
    }
    let idx = ROLES.iter().position(|(prefix, _)| prefix.is_prefix_of(scope)).map_or(u8::MAX, |i| i as u8);
    let info = (idx, PARAM.is_prefix_of(scope));
    cache.insert(scope, info);
    info
}

fn stack_state(cache: &mut HashMap<Scope, (u8, bool)>, stack: &ScopeStack) -> (&'static str, bool) {
    let mut best = u8::MAX;
    let mut has_param = false;
    for &s in &stack.scopes {
        let (idx, param) = scope_info(cache, s);
        if idx < best {
            best = idx;
        }
        has_param |= param;
    }
    let style = if best == u8::MAX { "" } else { ROLES[best as usize].1 };
    (style, has_param)
}

fn find_syntax(token: &str) -> Option<&'static SyntaxReference> {
    let idx = TOKEN_CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if let Some(&cached) = map.get(token) {
            return cached;
        }
        let found = SYNTAXES
            .find_syntax_by_token(token)
            .and_then(|s| SYNTAXES.syntaxes().iter().position(|x| std::ptr::eq(x, s)));
        map.insert(token.to_owned(), found);
        found
    });
    idx.map(|i| &SYNTAXES.syntaxes()[i])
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
    SCOPE_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        for line in code.split_inclusive('\n') {
            let mut start = 0;
            for (at, op) in parser.parse_line(line, &SYNTAXES).ok()? {
                append(&mut out, state.0, state.1, line.get(start..at)?);
                stack.apply(&op).ok()?;
                // Every span scans the active scopes. Avoid quadratic work on deeply nested generated code.
                if stack.len() > 96 {
                    return None;
                }
                state = stack_state(&mut cache, &stack);
                start = at;
            }
            append(&mut out, state.0, state.1, line.get(start..)?);
        }
        Some(out)
    })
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
