//! Text laid out the way the Python Freehand lays it out with rich: the same cell widths and the same word
//! wrapping (`rich._wrap.divide_line` and `Text.wrap`), so a reply breaks its lines where the Python one does.
//!
//! A style is kept the way rich writes one: space-separated names from the theme ("markdown.code", "rule") or
//! plain attributes ("bold", "dim"), a later name over an earlier one. It is resolved only when a line is drawn.

use unicode_width::UnicodeWidthChar;

/// A run of text in one style.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seg {
    pub text: String,
    pub style: String,
}

/// One row of the screen, as runs of styled text.
pub type Line = Vec<Seg>;

pub fn seg(text: impl Into<String>, style: impl Into<String>) -> Seg {
    Seg { text: text.into(), style: style.into() }
}

/// The style of text drawn in *inner* inside something drawn in *outer*.
pub fn under(outer: &str, inner: &str) -> String {
    match (outer.is_empty(), inner.is_empty()) {
        (true, _) => inner.to_string(),
        (_, true) => outer.to_string(),
        _ => format!("{outer} {inner}"),
    }
}

/// The cells a character takes on the terminal, as rich counts them: control characters take none.
#[inline]
pub fn char_cells(c: char) -> usize {
    if c.is_ascii() {
        let b = c as u8;
        return usize::from(b >= 0x20 && b != 0x7f);
    }
    let cp = c as u32;
    if (0x80..0xa0).contains(&cp) {
        return 0;
    }
    c.width().unwrap_or(0)
}

#[inline]
pub fn cell_len(text: &str) -> usize {
    if text.is_ascii() {
        return text.bytes().filter(|&b| b >= 0x20 && b != 0x7f).count();
    }
    text.chars().map(char_cells).sum()
}

pub fn line_len(line: &[Seg]) -> usize {
    line.iter().map(|s| cell_len(&s.text)).sum()
}

pub fn plain(line: &[Seg]) -> String {
    line.iter().map(|s| s.text.as_str()).collect()
}

fn push(line: &mut Line, text: &str, style: &str) {
    if !text.is_empty() {
        line.push(seg(text, style));
    }
}

/// *text* cut into lines at each newline; a newline at the end leaves an empty last line (rich's
/// `Text.split("\n", allow_blank=True)`).
pub fn split_lines(text: &[Seg]) -> Vec<Line> {
    if !text.iter().any(|s| s.text.as_bytes().contains(&b'\n')) {
        return vec![text.iter().filter(|s| !s.text.is_empty()).cloned().collect()];
    }
    let mut lines: Vec<Line> = vec![vec![]];
    for s in text {
        for (i, part) in s.text.split('\n').enumerate() {
            if i > 0 {
                lines.push(vec![]);
            }
            push(lines.last_mut().unwrap(), part, &s.style);
        }
    }
    lines
}

pub(crate) fn expand_tabs_str(text: &str, size: usize) -> std::borrow::Cow<'_, str> {
    if !text.as_bytes().contains(&b'\t') {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + size);
    let mut at = 0;
    for c in text.chars() {
        if c == '\t' {
            let spaces = size - at % size;
            for _ in 0..spaces {
                out.push(' ');
            }
            at += spaces;
        } else {
            out.push(c);
            at += char_cells(c);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Tabs turned into spaces up to the next stop every *size* cells (rich's `Text.expand_tabs`).
pub fn expand_tabs(line: &[Seg], size: usize) -> Line {
    if !line.iter().any(|s| s.text.as_bytes().contains(&b'\t')) {
        return line.to_vec();
    }
    let mut out = Vec::with_capacity(line.len());
    let mut at = 0;
    for s in line {
        if !s.text.as_bytes().contains(&b'\t') {
            at += cell_len(&s.text);
            if !s.text.is_empty() {
                out.push(s.clone());
            }
            continue;
        }
        let mut text = String::with_capacity(s.text.len() + size);
        for c in s.text.chars() {
            if c == '\t' {
                let spaces = size - at % size;
                for _ in 0..spaces {
                    text.push(' ');
                }
                at += spaces;
            } else {
                text.push(c);
                at += char_cells(c);
            }
        }
        push(&mut out, &text, &s.style);
    }
    out
}

fn expand_tabs_owned(line: Line, size: usize) -> Line {
    if !line.iter().any(|s| s.text.as_bytes().contains(&b'\t')) {
        return line;
    }
    expand_tabs(&line, size)
}

/// Upstream's `style._words` treats a CJK character as a word, with opening punctuation attached
/// to the following character and closing punctuation attached to the preceding word.
fn words(chars: &[char]) -> Vec<(usize, usize)> {
    fn cjk(c: char) -> bool {
        matches!(c, '\u{2e80}'..='\u{2fff}' | '\u{3040}'..='\u{30ff}' | '\u{3100}'..='\u{31ff}'
            | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{ac00}'..='\u{d7af}' | '\u{f900}'..='\u{faff}')
    }
    let open = |c: char| {
        !c.is_ascii() && matches!(c, '（' | '「' | '『' | '【' | '《' | '〈' | '〔' | '［' | '｛' | '“' | '‘')
    };
    let close = |c: char| {
        !c.is_ascii()
            && matches!(
                c,
                '，' | '。'
                    | '、'
                    | '；'
                    | '：'
                    | '！'
                    | '？'
                    | '）'
                    | '」'
                    | '』'
                    | '】'
                    | '》'
                    | '〉'
                    | '〕'
                    | '］'
                    | '｝'
                    | '”'
                    | '’'
                    | '…'
                    | '—'
                    | '·'
                    | '％'
            )
    };
    let mut out = vec![];
    let mut i = 0;
    while i < chars.len() {
        let start = i;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i == chars.len() {
            break;
        }
        let before = i;
        while i < chars.len() && open(chars[i]) {
            i += 1;
        }
        if i < chars.len() && cjk(chars[i]) {
            i += 1;
        } else if i != before || close(chars[i]) {
            while i < chars.len() && (open(chars[i]) || close(chars[i])) {
                i += 1;
            }
        } else {
            while i < chars.len() {
                let c = chars[i];
                if c.is_whitespace() || cjk(c) || open(c) || close(c) {
                    break;
                }
                i += 1;
            }
        }
        while i < chars.len() && close(chars[i]) {
            i += 1;
        }
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        out.push((start, i));
    }
    out
}

fn cells_of(chars: &[char]) -> usize {
    chars.iter().map(|&c| char_cells(c)).sum()
}

fn word_cells(word: &[char]) -> (usize, usize) {
    let mut trim_end = word.len();
    while trim_end > 0 && word[trim_end - 1].is_whitespace() {
        trim_end -= 1;
    }
    let trimmed_w = cells_of(&word[..trim_end]);
    let trail_w = cells_of(&word[trim_end..]);
    (trimmed_w, trimmed_w + trail_w)
}

/// The lengths, in chars, of the pieces *chars* is cut into so that each fits in *width* cells (rich's
/// `cells.chop_cells`).
fn chop_cells(chars: &[char], width: usize) -> Vec<usize> {
    let mut pieces = vec![0];
    let mut total = 0;
    for &c in chars {
        let w = char_cells(c);
        if total + w > width {
            pieces.push(1);
            total = w;
        } else {
            *pieces.last_mut().unwrap() += 1;
            total += w;
        }
    }
    pieces
}

/// Where rich breaks a line to fit *width* cells (`_wrap.divide_line`): the char offsets the next lines start at.
pub fn divide_line(chars: &[char], width: usize, fold: bool) -> Vec<usize> {
    let mut breaks = vec![];
    let mut offset = 0isize;
    for (start, end) in words(chars) {
        let word = &chars[start..end];
        let (trimmed_w, total_w) = word_cells(word);
        let length = trimmed_w as isize;
        if width as isize - offset >= length {
            offset += total_w as isize;
        } else if length > width as isize {
            if fold {
                let pieces = chop_cells(word, width);
                let (mut start, mut at) = (start, 0);
                for (k, &n) in pieces.iter().enumerate() {
                    if start > 0 {
                        breaks.push(start);
                    }
                    if k + 1 == pieces.len() {
                        offset = cells_of(&word[at..at + n]) as isize;
                    } else {
                        start += n;
                    }
                    at += n;
                }
            } else {
                if start > 0 {
                    breaks.push(start);
                }
                offset = total_w as isize;
            }
        } else if offset > 0 && start > 0 {
            breaks.push(start);
            offset = total_w as isize;
        }
    }
    breaks
}

/// *line* cut at the char offsets *at* (rich's `Text.divide`).
fn divide(line: &[Seg], at: &[usize]) -> Vec<Line> {
    let mut out: Vec<Line> = vec![vec![]];
    let mut cuts = at.iter().copied().peekable();
    let mut pos = 0;
    for s in line {
        let mut rest = s.text.as_str();
        let ascii = rest.is_ascii();
        let end = pos + if ascii { rest.len() } else { rest.chars().count() };
        while let Some(&cut) = cuts.peek().filter(|&&cut| cut < end) {
            let byte =
                if ascii { cut - pos } else { rest.char_indices().nth(cut - pos).map_or(rest.len(), |(b, _)| b) };
            push(out.last_mut().unwrap(), &rest[..byte], &s.style);
            out.push(vec![]);
            rest = &rest[byte..];
            pos = cut;
            cuts.next();
        }
        push(out.last_mut().unwrap(), rest, &s.style);
        pos = end;
    }
    out
}

/// *line* without its last *n* chars.
fn crop_chars(mut line: Line, mut n: usize) -> Line {
    while n > 0 {
        let Some(last) = line.last_mut() else { break };
        let len = last.text.chars().count();
        if len <= n {
            n -= len;
            line.pop();
        } else {
            let keep = last.text.char_indices().nth(len - n).map_or(0, |(b, _)| b);
            last.text.truncate(keep);
            n = 0;
        }
    }
    line
}

/// Spaces at the end of *line* beyond *size* chars taken off (rich's `Text.rstrip_end`).
fn rstrip_end(line: Line, size: usize) -> Line {
    let total_bytes: usize = line.iter().map(|s| s.text.len()).sum();
    if total_bytes <= size {
        return line;
    }
    let len: usize = line.iter().map(|s| s.text.chars().count()).sum();
    if len <= size {
        return line;
    }
    let mut spaces = 0;
    'outer: for s in line.iter().rev() {
        for c in s.text.chars().rev() {
            if c.is_whitespace() {
                spaces += 1;
            } else {
                break 'outer;
            }
        }
    }
    crop_chars(line, spaces.min(len - size))
}

/// *line* cut to *width* cells; a wide character the edge would split becomes a space (rich's `Text.truncate`).
pub fn truncate(line: Line, width: usize) -> Line {
    if line_len(&line) <= width {
        return line;
    }
    let mut out = Vec::with_capacity(line.len());
    let mut used = 0;
    for s in line {
        let seg_w = cell_len(&s.text);
        if used + seg_w <= width {
            used += seg_w;
            if !s.text.is_empty() {
                out.push(s);
            }
            if used == width {
                break;
            }
            continue;
        }
        let mut text = String::new();
        for c in s.text.chars() {
            let w = char_cells(c);
            if used + w > width {
                if used < width {
                    text.push(' ');
                    used = width;
                }
                break;
            }
            text.push(c);
            used += w;
        }
        push(&mut out, &text, &s.style);
        if used >= width {
            break;
        }
    }
    out
}

/// Lines of *text* at most *width* cells wide, broken where rich's `Text.wrap` breaks them (overflow "fold"): at
/// each newline, and before a word that no longer fits; a word longer than a line is cut. Spaces at the end of a
/// line stay, up to the width. Tabs stop every *tab_size* cells.
pub fn wrap_tabs(text: &[Seg], width: usize, tab_size: usize) -> Vec<Line> {
    wrap_for(text, width, tab_size, false)
}

/// A copy from the screen must join a soft wrap inside a word differently from a break between words.
/// Work from the original break points: clipping the last space can erase that distinction.
pub(crate) fn wrap_for(text: &[Seg], width: usize, tab_size: usize, marked: bool) -> Vec<Line> {
    let width = width.max(1);
    let mut out = vec![];
    for line in split_lines(text) {
        let mut total_bytes = 0usize;
        let mut has_tab = false;
        for s in &line {
            total_bytes += s.text.len();
            if !has_tab && s.text.as_bytes().contains(&b'\t') {
                has_tab = true;
            }
        }
        // Every Unicode char uses at least as many UTF-8 bytes as cells, so total_bytes <= width fits uncut.
        if !has_tab && total_bytes <= width {
            out.push(line);
            continue;
        }
        let line = expand_tabs_owned(line, tab_size);
        if has_tab && line.iter().map(|s| s.text.len()).sum::<usize>() <= width {
            out.push(line);
            continue;
        }
        let chars: Vec<char> = line.iter().flat_map(|s| s.text.chars()).collect();
        let at = divide_line(&chars, width, true);
        if at.is_empty() {
            out.push(truncate(rstrip_end(line, width), width));
            continue;
        }
        for (i, piece) in divide(&line, &at).into_iter().enumerate() {
            let mut piece = truncate(rstrip_end(piece, width), width);
            if marked {
                if let Some(&cut) = at.get(i).filter(|&&n| n > 0 && n < chars.len()) {
                    let mark = if chars[cut - 1].is_whitespace() { "\u{2063}" } else { "\u{2062}" };
                    let mut trailing_ws = 0usize;
                    let mut has_non_ws = false;
                    'scan: for s in piece.iter().rev() {
                        for c in s.text.chars().rev() {
                            if c.is_whitespace() {
                                trailing_ws += 1;
                            } else {
                                has_non_ws = true;
                                break 'scan;
                            }
                        }
                    }
                    if has_non_ws {
                        if trailing_ws > 0 {
                            piece = crop_chars(piece, trailing_ws);
                        }
                        piece.push(seg(mark, ""));
                    }
                }
            }
            out.push(piece);
        }
    }
    out
}

/// Rich tables break between words. A single word wider than its cell gets an ellipsis.
pub(crate) fn cell_lines(text: &[Seg], width: usize, trim: bool) -> Vec<Line> {
    if width == 0 {
        return vec![vec![]];
    }
    let mut out = vec![];
    for line in split_lines(text) {
        let mut total_bytes = 0usize;
        let mut has_tab = false;
        for s in &line {
            total_bytes += s.text.len();
            if !has_tab && s.text.as_bytes().contains(&b'\t') {
                has_tab = true;
            }
        }
        if !has_tab && total_bytes <= width {
            out.push(if trim { rstrip_end(line, 0) } else { line });
            continue;
        }
        let line = expand_tabs_owned(line, 8);
        if has_tab && line.iter().map(|s| s.text.len()).sum::<usize>() <= width {
            out.push(if trim { rstrip_end(line, 0) } else { line });
            continue;
        }
        let chars: Vec<_> = line.iter().flat_map(|s| s.text.chars()).collect();
        for piece in divide(&line, &divide_line(&chars, width, false)) {
            let mut piece = rstrip_end(piece, if trim { 0 } else { width });
            if line_len(&piece) > width {
                let style = piece
                    .iter()
                    .scan(0, |used, s| {
                        *used += cell_len(&s.text);
                        Some((*used, &s.style))
                    })
                    .find(|(used, _)| *used >= width)
                    .map(|(_, style)| style.clone())
                    .unwrap_or_default();
                piece = truncate(piece, width - 1);
                piece.push(seg("…", style));
            }
            out.push(piece);
        }
    }
    out
}

/// [`wrap_tabs`] with rich's console default of a tab stop every 8 cells.
pub fn wrap(text: &[Seg], width: usize) -> Vec<Line> {
    wrap_tabs(text, width, 8)
}

/// How many colours a terminal shows, as rich tells it from the environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorSystem {
    Standard,
    EightBit,
    TrueColor,
}

/// The colour system of a stream that is a terminal, from its environment (*env*), as rich's
/// `Console._detect_color_system` finds it: none on a dumb terminal, 24-bit when COLORTERM says so, else by the end
/// of TERM's name (256 colours for "-256color" and "-kitty", 16 otherwise).
pub fn color_system(env: impl Fn(&str) -> Option<String>) -> Option<ColorSystem> {
    let var = |k: &str| env(k).unwrap_or_default();
    if ["dumb", "unknown"].contains(&var("TERM").to_lowercase().as_str()) {
        return None;
    }
    if ["truecolor", "24bit"].contains(&var("COLORTERM").trim().to_lowercase().as_str()) {
        return Some(ColorSystem::TrueColor);
    }
    let term = var("TERM").trim().to_lowercase();
    let colors = term.rsplit_once('-').map_or(term.as_str(), |(_, c)| c);
    Some(if ["kitty", "256color"].contains(&colors) { ColorSystem::EightBit } else { ColorSystem::Standard })
}

/// The 16 colours rich takes a standard terminal to have (`rich._palettes.STANDARD_PALETTE`).
const STANDARD: [(i64, i64, i64); 16] = [
    (0, 0, 0),
    (170, 0, 0),
    (0, 170, 0),
    (170, 85, 0),
    (0, 0, 170),
    (170, 0, 170),
    (0, 170, 170),
    (170, 170, 170),
    (85, 85, 85),
    (255, 85, 85),
    (85, 255, 85),
    (255, 255, 85),
    (85, 85, 255),
    (255, 85, 255),
    (85, 255, 255),
    (255, 255, 255),
];

/// The SGR parameters for text in *hex* ("#rrggbb") in *system*, as rich's `Color.downgrade` and `get_ansi_codes`
/// give them: the colour itself, the nearest of the 256 (a greyish one on the grey ramp), or the nearest of the 16.
pub fn fg_codes(hex: &str, system: ColorSystem) -> String {
    let channel = |i: usize| i64::from_str_radix(hex.get(i..i + 2).unwrap_or("00"), 16).unwrap_or(0);
    rgb_codes([channel(1), channel(3), channel(5)], system)
}

pub(crate) fn rgb_codes([r, g, b]: [i64; 3], system: ColorSystem) -> String {
    match system {
        ColorSystem::TrueColor => format!("38;2;{r};{g};{b}"),
        ColorSystem::EightBit => {
            // colorsys.rgb_to_hls's lightness and saturation
            let (hi, lo) = (r.max(g).max(b) as f64 / 255.0, r.min(g).min(b) as f64 / 255.0);
            let l = (hi + lo) / 2.0;
            let s = if hi == lo {
                0.0
            } else if l <= 0.5 {
                (hi - lo) / (hi + lo)
            } else {
                (hi - lo) / (2.0 - hi - lo)
            };
            let n = if s < 0.15 {
                match crate::meter::pyround(l * 25.0) {
                    0 => 16,
                    25 => 231,
                    grey => 231 + grey,
                }
            } else {
                let six =
                    |c: i64| crate::meter::pyround(if c < 95 { c as f64 / 95.0 } else { 1.0 + (c - 95) as f64 / 40.0 });
                16 + 36 * six(r) + 6 * six(g) + six(b)
            };
            format!("38;5;{n}")
        }
        ColorSystem::Standard => {
            // rich's Palette.match: a weighted distance, the first of the nearest
            let distance = |&(r2, g2, b2): &(i64, i64, i64)| {
                let mean = (r + r2).div_euclid(2);
                let (dr, dg, db) = (r - r2, g - g2, b - b2);
                (((512 + mean) * dr * dr) >> 8) + 4 * dg * dg + (((767 - mean) * db * db) >> 8)
            };
            let n = (0..STANDARD.len()).min_by_key(|&i| distance(&STANDARD[i])).unwrap_or(0) as i64;
            (if n < 8 { 30 + n } else { 82 + n }).to_string()
        }
    }
}

pub(crate) fn background(code: &str) -> String {
    if let Ok(n) = code.parse::<u8>() {
        (n + 10).to_string()
    } else {
        code.replacen("38;", "48;", 1)
    }
}

/// *text* in the colour *hex*, as rich's `Style.render` writes it for *system*: no codes without one.
pub fn render_fg(text: &str, hex: &str, system: Option<ColorSystem>) -> String {
    match system {
        Some(system) if !text.is_empty() => format!("\x1b[{}m{text}\x1b[0m", fg_codes(hex, system)),
        _ => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What rich did for the headless activity line's colours (scripts/spinner_cases.py).
    fn spinner_cases() -> serde_json::Value {
        serde_json::from_str(include_str!("../tests/data/spinner.json")).unwrap()
    }

    fn system(name: &str) -> ColorSystem {
        match name {
            "standard" => ColorSystem::Standard,
            "256" => ColorSystem::EightBit,
            _ => ColorSystem::TrueColor,
        }
    }

    #[test]
    fn colours_are_written_as_rich_writes_them_for_each_colour_system() {
        let py = spinner_cases();
        for case in py["codes"].as_array().unwrap() {
            let hex = case[0].as_str().unwrap();
            for (name, want) in case[1].as_object().unwrap() {
                assert_eq!(render_fg("x", hex, Some(system(name))), want.as_str().unwrap(), "{hex} in {name}");
            }
        }
        assert_eq!(render_fg("x", "#A48BFF", None), "x"); // no colours: the text alone
        assert_eq!(render_fg("", "#A48BFF", Some(ColorSystem::TrueColor)), "");
    }

    #[test]
    fn the_colour_system_is_the_one_rich_finds_in_the_environment() {
        let py = spinner_cases();
        for case in py["color_system"].as_array().unwrap() {
            let env = case[0].as_object().unwrap().clone();
            let got = color_system(|k| env.get(k).and_then(|v| v.as_str()).map(String::from));
            assert_eq!(got, case[1].as_str().map(system), "{env:?}");
        }
    }

    fn lines(text: &str, width: usize) -> Vec<String> {
        wrap(&[seg(text, "")], width).iter().map(|l| plain(l)).collect()
    }

    #[test]
    fn wraps_before_the_word_that_does_not_fit() {
        assert_eq!(lines("one two three four", 9), ["one two ", "three ", "four"]);
        assert_eq!(lines("a\n\nb", 9), ["a", "", "b"]);
        assert_eq!(lines("", 9), [""]);
    }

    #[test]
    fn a_word_longer_than_the_line_is_cut() {
        assert_eq!(lines("ab abcdefghij", 4), ["ab ", "abcd", "efgh", "ij"]);
    }

    #[test]
    fn styles_follow_their_text_across_lines() {
        let out = wrap(&[seg("one ", "a"), seg("two three", "b")], 8);
        assert_eq!(out, vec![vec![seg("one ", "a"), seg("two ", "b")], vec![seg("three", "b")]]);
    }

    #[test]
    fn cjk_words_share_lines_with_latin_text_and_keep_their_punctuation() {
        assert_eq!(lines("Mixed 中文排版！中文的测试", 12), ["Mixed 中文排", "版！中文的测", "试"]);
        assert_eq!(lines("日本語の「長い」見出しを試す。", 10), ["日本語の", "「長い」見", "出しを試", "す。"]);
        assert_eq!(lines("Hello（世界），Python版本 ready", 13), ["Hello（世", "界），Python", "版本 ready"]);
        assert_eq!(lines("한글로 문장을 테스트합니다.", 11), ["한글로 문장", "을 테스트합", "니다."]);
    }

    #[test]
    fn wide_characters_take_two_cells() {
        assert_eq!(cell_len("日本"), 4);
        assert_eq!(lines("日本語の文", 4), ["日本", "語の", "文"]);
    }
}
