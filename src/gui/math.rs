//! Protect TeX before Markdown interprets escapes, emphasis and table separators. The delimiters and the
//! single-dollar test follow web/md.js. The original source stays available even when layout fails.
use eframe::egui::{self, Color32, ColorImage};
use latex_rust::{layout_with_em_size_pt, parse_with_options, render_svg, Color, Dim, MathFont, MathStyle};
use latex_rust::{ParseOptions, SvgOptions};
use pulldown_cmark::{Event, Options, Parser, Tag};
use regex::Regex;
use std::borrow::Cow;
use std::sync::{LazyLock, OnceLock};

const FIRST: u32 = 0xe000;
const LIMIT: usize = 1024;
const MAX_BYTES: usize = 8192;

pub fn marker(c: char) -> bool {
    (FIRST..FIRST + LIMIT as u32).contains(&(c as u32))
}

pub fn index(c: char) -> usize {
    (c as u32 - FIRST) as usize
}

fn looks_like_math(body: &str) -> bool {
    static DECIMAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]+[.,][0-9]+$").unwrap());
    static SIMPLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-zA-Z]{1,2}'*$|^[a-zA-Z][a-zA-Z0-9_]?\s*[-*/]\s*[a-zA-Z0-9_]").unwrap());
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z]{3}").unwrap());
    if DECIMAL.is_match(body) {
        return false;
    }
    body.chars().any(|c| c.is_ascii_digit() || "\\^_=+<>{}|".contains(c))
        || SIMPLE.is_match(body)
        || (!WORD.is_match(body)
            && body.chars().any(|c| c.is_ascii_alphanumeric())
            && body.chars().all(|c| c.is_ascii_alphanumeric() || c.is_whitespace() || "'()[],.!:;*/-".contains(c)))
}

fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn closing(text: &str, start: usize, open: &str, stop: usize) -> Option<usize> {
    let prefix = &text[..start];
    let single = open == "$";
    if prefix.ends_with('\\') || (single && prefix.ends_with(|c| word(c) || c == '$')) {
        return None;
    }
    let bare = open.starts_with(r"\begin");
    if bare && !prefix.rsplit('\n').next()?.trim().is_empty() {
        return None;
    }
    let offset = start + open.len();
    let rest = text.get(offset..text.floor_char_boundary(stop.min(offset + MAX_BYTES)))?;
    let end;
    let close = match open {
        "$" | "$$" => open,
        r"\(" => r"\)",
        r"\[" => r"\]",
        _ => {
            end = open.replacen("begin", "end", 1);
            &end
        }
    };
    let body = if single { rest.split('\n').next()? } else { rest };
    let at = body.match_indices(close).find_map(|(i, _)| {
        let escaped = open.starts_with('$') && body[..i].bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1;
        (!escaped).then_some(i)
    })?;
    let content = &body[..at];
    let next = offset + at + close.len();
    if content.trim().is_empty() || (bare && !text[next..].split('\n').next()?.trim().is_empty()) {
        return None;
    }
    if single
        && (content.trim() != content
            || text[next..].starts_with(|c| word(c) || "$({".contains(c))
            || !looks_like_math(content))
    {
        return None;
    }
    Some(next)
}

/// The first pass only identifies literal regions. Private-use markers last for one parse, never on disk.
pub fn protect(text: &str, opts: Options) -> (Cow<'_, str>, Vec<&str>) {
    // Fast-reject replies without TeX delimiters before running regex or a full markdown scan.
    let bytes = text.as_bytes();
    let has_bs = bytes.contains(&b'\\');
    let has_dollar = bytes.contains(&b'$');
    if (!has_bs && !has_dollar) || text.contains(marker) {
        return (Cow::Borrowed(text), vec![]);
    }
    if !has_bs
        && !text.contains("$$")
        && !text.lines().any(|l| l.as_bytes().iter().filter(|&&b| b == b'$').count() >= 2)
    {
        return (Cow::Borrowed(text), vec![]);
    }
    static OPEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\\(?:\(|\[|begin\{(?:align|equation|gather)\*?\})|\$\$?").unwrap());
    if !OPEN.is_match(text) {
        return (Cow::Borrowed(text), vec![]);
    }
    let mut literals = Parser::new_ext(text, opts)
        .into_offset_iter()
        .filter_map(|(event, range)| {
            matches!(
                event,
                Event::Code(_)
                    | Event::Html(_)
                    | Event::InlineHtml(_)
                    | Event::Start(Tag::CodeBlock(_) | Tag::Link { .. } | Tag::Image { .. } | Tag::HtmlBlock)
            )
            .then_some(range)
        })
        .peekable();
    let mut out = String::new();
    let mut formulas = Vec::new();
    let mut cursor = 0;
    for m in OPEN.find_iter(text) {
        if m.start() < cursor {
            continue;
        }
        while literals.peek().is_some_and(|span| span.end <= m.start()) {
            literals.next();
        }
        let stop = literals.peek().map_or(text.len(), |span| span.start);
        if m.end() > stop {
            continue;
        }
        if let Some(end) = closing(text, m.start(), m.as_str(), stop) {
            out.push_str(&text[cursor..m.start()]);
            out.push(char::from_u32(FIRST + formulas.len() as u32).unwrap());
            formulas.push(&text[m.start()..end]);
            cursor = end;
            if formulas.len() == LIMIT {
                break;
            }
        }
    }
    if formulas.is_empty() {
        return (Cow::Borrowed(text), formulas);
    }
    out.push_str(&text[cursor..]);
    (Cow::Owned(out), formulas)
}

pub fn parts(source: &str) -> (&str, bool) {
    let (skip, display) = if source.starts_with(r"\begin") {
        (0, true)
    } else if source.starts_with("$$") || source.starts_with(r"\[") {
        (2, true)
    } else if source.starts_with(r"\(") {
        (2, false)
    } else {
        (1, false)
    };
    (source[skip..source.len() - skip].trim(), display)
}

/// Only the renderer's glyph paths reach resvg. Check dimensions before allocating any pixels.
pub fn render(body: &str, display: bool, color: Color32) -> Option<ColorImage> {
    static FONT: OnceLock<Option<MathFont>> = OnceLock::new();
    if body.is_empty() || body.len() > MAX_BYTES {
        return None;
    }
    let font = FONT.get_or_init(|| MathFont::stix_two_math().ok()).as_ref()?;
    let wrapped;
    let body = if display && body.contains(r"\\") && !body.contains(r"\begin{") {
        wrapped = format!(r"\begin{{aligned}}{body}\end{{aligned}}");
        &wrapped
    } else {
        body
    };
    let (node, _) = parse_with_options(body, &ParseOptions::new().with_max_depth(32)).ok()?;
    let opts = SvgOptions {
        color: Color::rgb(color.r(), color.g(), color.b()),
        font_size_pt: Dim::from_i64(if display { 14 } else { 12 }),
        display,
    };
    let style = if display { MathStyle::Display } else { MathStyle::Text };
    let tree = layout_with_em_size_pt(&node, font, style, &opts.font_size_pt).ok()?;
    let em = |v: &Dim| f32::from_bits(v.to_ieee32_bits());
    let (w, h) = (em(&tree.width), em(&tree.height) + em(&tree.depth));
    if !(w > 0. && w <= 96. && h > 0. && h <= 48. && w * h <= 720.) {
        return None;
    }
    let svg = render_svg(&tree, font, &opts).ok()?;
    if svg.len() > 2_000_000 {
        return None;
    }
    let hint = egui::load::SizeHint::Scale(2.0.into());
    egui_extras::image::load_svg_bytes_with_size(svg.as_bytes(), hint, &Default::default()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_variables_and_incomplete_input_are_preserved() {
        for text in [
            "costs $5 or $10",
            "echo $HOME and $PATH",
            "price: $5, tax $1.20.",
            "$3.50$ each",
            "`$x$` in code",
            "run `echo $$` for the pid",
            r"\$x\$ and \$5",
            r"\$$x^2$$",
            "an unfinished $x^2",
            "pay $5, then $10",
            "$5,$6 and $7",
            "cost is $5-$10",
            "$AU/$NZ rates",
            "set $a, $b and $c",
            "run $x; then $y",
            "got $20! and $30!",
            "$10 (was $12)",
            "$PATH:$HOME",
            "echo $a/$b",
            "$(pwd) and $(date)",
            "$f$(x) and the $n$th",
            "```latex\n$\\frac{x}{y}$\n```",
            "before $x `test` y$",
            "![alt $x$](./$a$.png) [$b$](https://example.org/$c$)",
            "test \u{e000} $a$",
        ] {
            assert!(protect(text, Options::empty()).1.is_empty(), "{text}");
        }
    }

    #[test]
    fn delimiters_follow_the_web_page() {
        for example in [
            "$f(x)$",
            "$O(n)$",
            "$f'(x)$",
            "$(a, b)$",
            "$[a, b]$",
            "$x, y, z$",
            "$-x$",
            "$x!$",
            "$(a-b)/c$",
            "$0$",
            r"$\frac{a}{b}$",
            r"\(\alpha\)",
            r"\[\sqrt{2}\]",
            "$$x % hidden\n+ y$$",
            r"$$a=b\\$$",
        ] {
            let text = format!("so {example} holds");
            assert_eq!(protect(&text, Options::empty()).1, [example]);
        }
        let bare = "\\begin{align*}\na &= 1 \\\\\nb &= 2\n\\end{align*}";
        assert_eq!(protect(bare, Options::empty()).1, [bare]);
        assert!(protect(&format!("write {bare} here"), Options::empty()).1.is_empty());
    }

    #[test]
    fn typesets_formulae_locally_and_limits_layout_before_rasterization() {
        for source in [
            r"$x_i^2$",
            r"$$\frac{a}{b}$$",
            r"\(\alpha\)",
            r"\[\sqrt{2}\]",
            r"$$\sum_{i=1}^{n} x_i$$",
            r"$$\begin{pmatrix}a&b\\c&d\end{pmatrix}$$",
            r"\begin{align}a &= 1 \\ b &= 2\end{align}",
            "$$a = b\n\\\\\nc$$",
            "$$x % hidden\n+ y$$",
        ] {
            let (body, display) = parts(source);
            let image = render(body, display, Color32::WHITE).unwrap_or_else(|| panic!("{source}"));
            assert!(image.pixels().iter().any(|p| p.a() > 0));
            assert!(image.pixels().len() < 1_100_000);
        }
        for body in [r"\notARealCommand{z}", r"\sqrt{", &"x".repeat(500), &"x".repeat(MAX_BYTES + 1)] {
            assert!(render(body, true, Color32::BLACK).is_none());
        }
    }
}
