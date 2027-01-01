//! Keep layouts in RGB. Map only the changed screen rows to the terminal's requested color depth.
use crate::rich::ColorSystem;
use std::sync::LazyLock;

type Rgb = [i32; 3];
type Depth = Option<ColorSystem>;

fn depth(env: impl Fn(&str) -> String) -> Depth {
    if !env("NO_COLOR").is_empty() {
        return None;
    }
    match env("PROMPT_TOOLKIT_COLOR_DEPTH").as_str() {
        "DEPTH_1_BIT" => None,
        "DEPTH_4_BIT" => Some(ColorSystem::Standard),
        "DEPTH_8_BIT" => Some(ColorSystem::EightBit),
        "DEPTH_24_BIT" => Some(ColorSystem::TrueColor),
        _ if matches!(env("COLORTERM").to_ascii_lowercase().as_str(), "truecolor" | "24bit") => {
            Some(ColorSystem::TrueColor)
        }
        _ => match env("TERM").to_ascii_lowercase().as_str() {
            "dumb" | "unknown" => None,
            "linux" | "eterm-color" => Some(ColorSystem::Standard),
            _ => Some(ColorSystem::EightBit),
        },
    }
}

fn screen_depth() -> Depth {
    static DEPTH: LazyLock<Depth> = LazyLock::new(|| depth(|k| std::env::var(k).unwrap_or_default()));
    *DEPTH
}

pub(super) fn screen_into(row: &str, out: &mut String) {
    convert_into(row, screen_depth(), false, out);
}

/// The conversation is rendered by Rich first. Full-screen input and search highlighting use the
/// prompt_toolkit palette, while the scrollback retains the log's original colors.
pub(super) fn log(text: &str) -> std::borrow::Cow<'_, str> {
    static SYSTEM: LazyLock<Depth> = LazyLock::new(|| {
        crate::rich::color_system(|k| std::env::var(k).ok())
            .filter(|_| std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()))
    });
    convert(text, *SYSTEM, true)
}

#[inline]
fn distance([r, g, b]: Rgb, [x, y, z]: Rgb) -> i32 {
    let (dr, dg, db) = (r - x, g - y, b - z);
    dr * dr + dg * dg + db * db
}

/// The nearest point of the 6×6×6 cube, or a closer gray. Skip the user's configurable first 16 colors.
#[inline]
fn indexed(rgb: Rgb) -> i32 {
    const STEPS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let nearest = |v: i32| {
        if v < 48 {
            0
        } else if v <= 115 {
            1
        } else if v <= 155 {
            2
        } else if v <= 195 {
            3
        } else if v <= 235 {
            4
        } else {
            5
        }
    };
    let cube = [nearest(rgb[0]), nearest(rgb[1]), nearest(rgb[2])];
    let gray = ((rgb[0] + rgb[1] + rgb[2] - 24 + 14) / 30).clamp(0, 23);
    if distance(rgb, [8 + 10 * gray; 3]) < distance(rgb, [STEPS[cube[0]], STEPS[cube[1]], STEPS[cube[2]]]) {
        232 + gray
    } else {
        16 + (36 * cube[0] + 6 * cube[1] + cube[2]) as i32
    }
}

fn basic(rgb: Rgb, exclude: Option<i32>) -> i32 {
    const COLORS: [(i32, Rgb); 16] = [
        (30, [0, 0, 0]),
        (37, [229; 3]),
        (90, [127; 3]),
        (97, [255; 3]),
        (31, [205, 0, 0]),
        (32, [0, 205, 0]),
        (33, [205, 205, 0]),
        (34, [0, 0, 205]),
        (35, [205, 0, 205]),
        (36, [0, 205, 205]),
        (91, [255, 0, 0]),
        (92, [0, 255, 0]),
        (93, [255, 255, 0]),
        (94, [0, 0, 255]),
        (95, [255, 0, 255]),
        (96, [0, 255, 255]),
    ];
    let max_c = rgb[0].max(rgb[1]).max(rgb[2]);
    let min_c = rgb[0].min(rgb[1]).min(rgb[2]);
    let saturated = max_c - min_c > 15;
    let mut best_code = 30;
    let mut best_dist = i32::MAX;
    for &(code, c) in &COLORS {
        if Some(code) == exclude || (saturated && matches!(code, 30 | 97)) {
            continue;
        }
        let d = distance(rgb, c);
        if d < best_dist {
            best_dist = d;
            best_code = code;
        }
    }
    best_code
}

fn palette(n: u8) -> Rgb {
    const SCALE: [i32; 6] = [0, 95, 135, 175, 215, 255];
    match n {
        0..=15 => [0; 3], // Rich uses the short ANSI codes for these.
        16..=231 => {
            let i = usize::from(n - 16);
            [SCALE[i / 36], SCALE[(i / 6) % 6], SCALE[i % 6]]
        }
        _ => [8 + 10 * i32::from(n - 232); 3],
    }
}

#[inline]
fn passthrough(text: &str, system: Depth, log: bool) -> bool {
    !text.as_bytes().contains(&0x1b) || (system == Some(ColorSystem::TrueColor) && (log || !text.contains(";5;")))
}

#[inline]
fn parse_u8_fast(s: &str) -> Option<u8> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 3 {
        return None;
    }
    let mut v = 0u16;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + u16::from(c - b'0');
    }
    (v <= 255).then_some(v as u8)
}

#[inline]
fn push_u8(out: &mut String, n: i32) {
    let n = n as u32;
    if n >= 100 {
        out.push((b'0' + (n / 100) as u8) as char);
        out.push((b'0' + ((n / 10) % 10) as u8) as char);
        out.push((b'0' + (n % 10) as u8) as char);
    } else if n >= 10 {
        out.push((b'0' + (n / 10) as u8) as char);
        out.push((b'0' + (n % 10) as u8) as char);
    } else {
        out.push((b'0' + n as u8) as char);
    }
}

fn rewrite_sgr(params: &str, system: Depth, log: bool, out: &mut String) {
    out.push_str("\x1b[");
    let mark = out.len();
    let mut fields = params.split(';');
    let mut foreground = None;
    let mut first = true;
    macro_rules! sep {
        () => {
            if first {
                first = false;
            } else {
                out.push(';');
            }
        };
    }
    while let Some(field) = fields.next() {
        if field != "38" && field != "48" {
            if system.is_some() || !matches!(parse_u8_fast(field), Some(30..=37 | 40..=47 | 90..=97 | 100..=107)) {
                sep!();
                out.push_str(field);
            }
            continue;
        }
        let rgb = match fields.next() {
            Some("2") => [
                fields.next().and_then(parse_u8_fast).unwrap_or(0) as i32,
                fields.next().and_then(parse_u8_fast).unwrap_or(0) as i32,
                fields.next().and_then(parse_u8_fast).unwrap_or(0) as i32,
            ],
            Some("5") => {
                let Some(n) = fields.next().and_then(parse_u8_fast) else { continue };
                if system.is_none() {
                    continue;
                }
                if log || n < 16 || system == Some(ColorSystem::EightBit) {
                    sep!();
                    out.push_str(field);
                    out.push_str(";5;");
                    push_u8(out, n as i32);
                    continue;
                }
                palette(n)
            }
            _ => continue,
        };
        let Some(system) = system else { continue };
        sep!();
        if system == ColorSystem::TrueColor {
            out.push_str(field);
            out.push_str(";2;");
            push_u8(out, rgb[0]);
            out.push(';');
            push_u8(out, rgb[1]);
            out.push(';');
            push_u8(out, rgb[2]);
        } else if log {
            let fg = crate::rich::rgb_codes(rgb.map(i64::from), system);
            if field == "38" {
                out.push_str(&fg);
            } else {
                out.push_str(&crate::rich::background(&fg));
            }
        } else if system == ColorSystem::EightBit {
            out.push_str(field);
            out.push_str(";5;");
            push_u8(out, indexed(rgb));
        } else if field == "38" {
            let code = basic(rgb, None);
            foreground = Some((rgb, code));
            push_u8(out, code);
        } else {
            let exclude = foreground.filter(|(fg, _)| *fg != rgb).map(|(_, code)| code);
            push_u8(out, basic(rgb, exclude) + 10);
        }
    }
    if out.len() == mark {
        out.truncate(mark - 2);
    } else {
        out.push('m');
    }
}

fn convert_into(text: &str, system: Depth, log: bool, out: &mut String) {
    if passthrough(text, system, log) {
        out.push_str(text);
        return;
    }
    let bytes = text.as_bytes();
    let mut last = 0;
    let mut i = 0;
    while let Some(rel) = bytes[i..].iter().position(|&b| b == 0x1b) {
        i += rel;
        if i + 2 < bytes.len() && bytes[i + 1] == b'[' {
            let start = i + 2;
            let mut j = start;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                j += 1;
            }
            if j > start && j < bytes.len() && bytes[j] == b'm' {
                let params = &text[start..j];
                // When colors are enabled, SGR sequences without 38/48 pass through verbatim.
                if system.is_some() && !params.contains("38") && !params.contains("48") {
                    i = j + 1;
                    continue;
                }
                out.push_str(&text[last..i]);
                rewrite_sgr(params, system, log, out);
                i = j + 1;
                last = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[last..]);
}

#[cfg(test)]
fn adapt(text: &str, system: Depth) -> std::borrow::Cow<'_, str> {
    convert(text, system, false)
}

fn convert(text: &str, system: Depth, log: bool) -> std::borrow::Cow<'_, str> {
    if passthrough(text, system, log) {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    convert_into(text, system, log, &mut out);
    out.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles_survive_color_conversion_and_identical_basic_foregrounds_stay_visible() {
        let marked = "\x1b[1;38;2;164;139;255;48;2;156;156;161mselected\x1b[0m";
        assert_eq!(adapt(marked, None), "\x1b[1mselected\x1b[0m");
        assert_eq!(adapt(marked, Some(ColorSystem::EightBit)), "\x1b[1;38;5;141;48;5;247mselected\x1b[0m");
        assert_eq!(adapt(marked, Some(ColorSystem::TrueColor)), marked);
        let close = "\x1b[38;2;126;126;126;48;2;127;127;127m";
        assert_eq!(adapt(close, Some(ColorSystem::Standard)), "\x1b[90;43m");
        assert_eq!(depth(|k| if k == "TERM" { "linux".into() } else { String::new() }), Some(ColorSystem::Standard));
        assert_eq!(depth(|k| if k == "TERM" { "dumb".into() } else { String::new() }), None);
    }

    #[test]
    fn advertised_true_color_obeys_depth_overrides() {
        for value in ["truecolor", "24BIT"] {
            let named = |name: &str| if name == "COLORTERM" { value.to_string() } else { String::new() };
            assert_eq!(depth(named), Some(ColorSystem::TrueColor));
            assert_eq!(depth(|k| if k == "NO_COLOR" { "1".into() } else { named(k) }), None);
            assert_eq!(
                depth(|k| if k == "PROMPT_TOOLKIT_COLOR_DEPTH" { "DEPTH_8_BIT".into() } else { named(k) }),
                Some(ColorSystem::EightBit)
            );
        }
    }

    #[test]
    fn indexed_thresholds_match_cube_distance_for_all_bytes() {
        const STEPS: [i32; 6] = [0, 95, 135, 175, 215, 255];
        for r in (0..=255).step_by(5) {
            for g in (0..=255).step_by(17) {
                for b in (0..=255).step_by(51) {
                    let rgb = [r, g, b];
                    let nearest = |v: i32| STEPS.iter().enumerate().min_by_key(|(_, n)| (v - **n).abs()).unwrap().0;
                    let cube = rgb.map(nearest);
                    let gray = ((rgb.iter().sum::<i32>() - 24 + 14) / 30).clamp(0, 23);
                    let expected = if distance(rgb, [8 + 10 * gray; 3]) < distance(rgb, cube.map(|i| STEPS[i])) {
                        232 + gray
                    } else {
                        16 + (36 * cube[0] + 6 * cube[1] + cube[2]) as i32
                    };
                    assert_eq!(indexed(rgb), expected, "rgb={rgb:?}");
                }
            }
        }
    }
}
