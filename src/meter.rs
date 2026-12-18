//! The context bar in the footer, and the slam it plays when the model shrinks its own context (Python's `meter.py`).
//!
//! At rest the bar sits in the footer, filled with the accent. When the model edits its context the bar moves up to
//! a stage between the activity line and the input, sliding to the left edge with its length unchanged (TRAVEL
//! frames). There "The model is editing its own context" shimmers behind a breathing diamond for a while (WAIT), the
//! slam plays, the result line holds (HOLD) and the bar slides back down; the result line then stays in the log
//! exactly as it was on the stage.
//!
//! The slam follows a 30 fps keyframe plan (drawn at 60 fps, positions interpolated): the edge pulls back a little
//! (frames 16-30), slams back to the new level with a light trail (30-44), and on impact (44) the number turns white,
//! sparks fly above and below and the stage shakes by a column, before a damped wobble settles it. Glow and scaling,
//! which a terminal cannot draw, become brighter cells and round font-dot sparks; backgrounds stay untouched so the
//! effect works on any terminal colours.
//!
//! Everything here is pure, the time passed in, and computed the way Python computes it (its rounding, its random
//! numbers): the tests compare frame by frame with what Python draws (`tests/data/meter.json`, which
//! `scripts/meter_cases.py` writes).

use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// Keyframes, in frames of a 30 fps clock.
pub const FPS: f64 = 30.0;
const ARM: f64 = 16.0;
const GO: f64 = 30.0;
const HIT: f64 = 44.0;
const END: f64 = 90.0;
/// Frames to move between the footer and the stage, each way.
const TRAVEL: f64 = 10.0;
/// Frames on the stage before the slam starts, and after it ends.
const WAIT: f64 = 60.0;
const HOLD: f64 = 45.0;
pub const TOTAL: f64 = 2.0 * TRAVEL + WAIT + END + HOLD;
/// Seconds: one pulse of the working dot.
pub const BREATH: f64 = 2.6;
/// Seconds: the shortest light sweep.
const SWEEP: f64 = 3.0;
/// Seconds: one breath of the diamond while the edit is under way.
const PULSE: f64 = 1.2;
/// Redraws a second while a slam plays.
pub const REFRESH: f64 = 60.0;
/// Sparks, the label, the bar, sparks.
pub const STAGE_ROWS: usize = 4;
const WHITE: &str = "#ffffff";
/// A thin line; a longer thin line; a solid bar in 1/8 cells.
pub const KINDS: [&str; 3] = ["line", "wide", "block"];
const PARTS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];

/// The colours the meter draws with: a theme's palette (Python's `style.PALETTES`), the roles it uses.
pub struct Palette {
    pub accent: &'static str,
    pub text: &'static str,
    pub dim: &'static str,
    pub rule: &'static str,
    pub ok: &'static str,
    pub err: &'static str,
    pub warn: &'static str,
    pub code: &'static str,
    pub string: &'static str,
    pub number: &'static str,
    pub add_bg: &'static str,
    pub del_bg: &'static str,
    pub add: &'static str,
    pub del: &'static str,
    pub band: &'static str,
    pub shell: &'static str,
    /// The logo's ribbon, s1..s8, from its left tip to its right one.
    pub spectrum: [&'static str; 8],
}

/// The dark theme's palette.
pub const DARK: Palette = Palette {
    accent: "#A48BFF",
    text: "#F5F5F2",
    dim: "#9C9CA1",
    rule: "#55555C",
    ok: "#5CC98B",
    err: "#FF6B6B",
    warn: "#F2B84B",
    code: "#8FB6FF",
    string: "#9AD9AE",
    number: "#EDC27A",
    add_bg: "#14361F",
    del_bg: "#451A20",
    add: "#7EE2A8",
    del: "#FFA8B4",
    band: "#26262B",
    shell: "#FF4D8D",
    spectrum: ["#FFC42E", "#FF8A2A", "#FF4A4A", "#FF4D8D", "#D43DD0", "#7A4DFF", "#3A78FF", "#22C3F3"],
};

/// The light theme's palette: on paper the stops are a little deeper, so a thin stroke in the lightest of them does
/// not vanish.
pub const LIGHT: Palette = Palette {
    accent: "#6B3FF2",
    text: "#0B0B0C",
    dim: "#66666B",
    rule: "#B4B4AE",
    ok: "#1A7F37",
    err: "#CF222E",
    warn: "#8F5F00",
    code: "#2A5FD1",
    string: "#22723F",
    number: "#8A5300",
    add_bg: "#DCF3E0",
    del_bg: "#FBE2E0",
    add: "#1A7F37",
    del: "#CF222E",
    band: "#E9E9E4",
    shell: "#D92A5E",
    spectrum: ["#D49400", "#E86A0C", "#EC3B3B", "#EC3A7C", "#C232BE", "#6B3FF2", "#2F6BF0", "#0FA3D6"],
};

/// The palette for the theme *setting* (Python's `style.detect`): dark or light as named, else (`auto`, or none) by
/// COLORFGBG, defaulting to dark. The terminal can override this fallback with its OSC 11 response.
pub fn palette(setting: Option<&str>, colorfgbg: Option<&str>) -> &'static Palette {
    match setting {
        Some("dark") => &DARK,
        Some("light") => &LIGHT,
        _ => match colorfgbg.and_then(|v| v.rsplit(';').next()).and_then(|b| b.trim().parse::<i64>().ok()) {
            Some(7 | 15) => &LIGHT,
            _ => &DARK,
        },
    }
}

/// Seconds on a clock that only goes forward (Python's `time.monotonic`), from the first time it is read.
pub fn mono() -> f64 {
    mono_of(Instant::now())
}

/// The same clock at the instant *at*.
pub fn mono_of(at: Instant) -> f64 {
    static T0: OnceLock<Instant> = OnceLock::new();
    at.saturating_duration_since(*T0.get_or_init(Instant::now)).as_secs_f64()
}

/// Python's `round()` of a float: halves go to the even neighbour.
pub fn pyround(x: f64) -> i64 {
    x.round_ties_even() as i64
}

#[inline]
fn channels_u8(c: &str) -> [u8; 3] {
    let at = |i: usize| c.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok()).unwrap_or(0);
    [at(1), at(3), at(5)]
}

#[inline]
fn channels(c: &str) -> [f64; 3] {
    channels_u8(c).map(f64::from)
}

#[inline]
fn blend_rgb(x: [f64; 3], y: [f64; 3], t: f64) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    let mix = |i: usize| pyround(x[i] + (y[i] - x[i]) * t) as u8;
    [mix(0), mix(1), mix(2)]
}

pub fn blend(a: &str, b: &str, t: f64) -> String {
    let [r, g, b] = blend_rgb(channels(a), channels(b), t);
    format!("#{r:02x}{g:02x}{b:02x}")
}

fn oklch_cached(c: &str) -> (f64, f64, f64) {
    static KNOWN: OnceLock<[(f64, f64, f64); 4]> = OnceLock::new();
    let table = KNOWN.get_or_init(|| [oklch(DARK.dim), oklch(DARK.accent), oklch(LIGHT.dim), oklch(LIGHT.accent)]);
    if c == DARK.dim {
        table[0]
    } else if c == DARK.accent {
        table[1]
    } else if c == LIGHT.dim {
        table[2]
    } else if c == LIGHT.accent {
        table[3]
    } else {
        oklch(c)
    }
}

fn oklch(c: &str) -> (f64, f64, f64) {
    let lin = |v: f64| {
        let v = v / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let [r, g, b] = channels(c).map(lin);
    let cube = |x: f64| x.powf(1.0 / 3.0);
    let l = cube(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b);
    let m = cube(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b);
    let s = cube(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b);
    let big_l = 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s;
    let a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s;
    let bb = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s;
    (big_l, a.hypot(bb), bb.atan2(a))
}

/// Linear sRGB from OKLCH given precomputed `(cos h, sin h)`, or None outside sRGB gamut.
fn oklch_to_rgb(big_l: f64, c: f64, cos_h: f64, sin_h: f64) -> Option<[f64; 3]> {
    let (a, b) = (c * cos_h, c * sin_h);
    let l = (big_l + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m = (big_l - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s = (big_l - 0.0894841775 * a - 1.2914855480 * b).powi(3);
    let rgb = [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    ];
    if rgb.iter().any(|&v| v < -1e-4 || v > 1.0 + 1e-4) {
        return None;
    }
    Some(rgb)
}

fn encode_rgb(rgb: [f64; 3]) -> [u8; 3] {
    let enc = |v: f64| {
        let v = v.clamp(0.0, 1.0);
        let e = if v <= 0.0031308 { 12.92 * v } else { 1.055 * v.max(0.0).powf(1.0 / 2.4) - 0.055 };
        pyround(255.0 * e) as u8
    };
    [enc(rgb[0]), enc(rgb[1]), enc(rgb[2])]
}

/// Exact RGB channels of `tint`, avoiding hex round-trips on the 30 fps activity line.
pub(crate) fn tint_rgb(grey: &str, colour: &str, t: f64, lift: f64) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    let (l0, (l1, c1, h)) = (oklch_cached(grey).0, oklch_cached(colour));
    let (cos_h, sin_h) = (h.cos(), h.sin());
    let (l, mut c) = (l0 + (l1 + lift - l0) * t, c1 * t);
    while c > 0.0 && oklch_to_rgb(l, c, cos_h, sin_h).is_none() {
        c -= 0.005;
    }
    oklch_to_rgb(l, c.max(0.0), cos_h, sin_h)
        .map(encode_rgb)
        .unwrap_or_else(|| blend_rgb(channels(grey), channels(colour), t))
}

/// From *grey* (its lightness only) to *colour* along that colour's own hue, so every step in between is the same
/// colour, only greyer, never drifting toward yellow or blue the way a plain RGB blend does. *lift* moves the far end's
/// lightness; chroma is trimmed where the terminal's sRGB cannot show it.
pub fn tint(grey: &str, colour: &str, t: f64, lift: f64) -> String {
    let [r, g, b] = tint_rgb(grey, colour, t, lift);
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Colours for n letters with a band of light sweeping slowly along them: grey letters lit toward white on a dark
/// terminal, toward the text colour on a light one. No hue at all, so nothing in between can look muddy.
pub fn shimmer(n: usize, secs: f64, p: &Palette, dark: bool) -> Vec<String> {
    let peak = if dark { WHITE } else { p.text };
    let (x, y) = (channels(p.dim), channels(peak));
    let period = SWEEP.max((n as f64 + 8.0) / 9.0); // about nine letters a second, at least SWEEP seconds a pass
    let centre = (secs.rem_euclid(period) / period) * (n as f64 + 8.0) - 4.0;
    (0..n)
        .map(|i| {
            let lit = (1.0 - (i as f64 - centre).abs() / 5.0).max(0.0).powf(1.2);
            let [r, g, b] = blend_rgb(x, y, 0.9 * lit);
            format!("#{r:02x}{g:02x}{b:02x}")
        })
        .collect()
}

/// Paint *text* with `shimmer` directly into *out*, producing the same ANSI runs without intermediate hex strings.
pub(crate) fn paint_shimmer_into(text: &str, secs: f64, p: &Palette, dark: bool, out: &mut String) {
    use std::fmt::Write;
    let n = text.chars().count();
    if n == 0 {
        return;
    }
    let peak = if dark { WHITE } else { p.text };
    let (x, y) = (channels(p.dim), channels(peak));
    let period = SWEEP.max((n as f64 + 8.0) / 9.0);
    let centre = (secs.rem_euclid(period) / period) * (n as f64 + 8.0) - 4.0;
    let mut prev: Option<[u8; 3]> = None;
    for (i, ch) in text.chars().enumerate() {
        let lit = (1.0 - (i as f64 - centre).abs() / 5.0).max(0.0).powf(1.2);
        let rgb = blend_rgb(x, y, 0.9 * lit);
        if prev != Some(rgb) {
            if prev.is_some() {
                out.push_str("\x1b[0m");
            }
            let _ = write!(out, "\x1b[38;2;{};{};{}m", rgb[0], rgb[1], rgb[2]);
            prev = Some(rgb);
        }
        out.push(ch);
    }
    if prev.is_some() {
        out.push_str("\x1b[0m");
    }
}

/// Paint *text* in one RGB color directly into *out*.
pub(crate) fn paint_rgb_into(text: &str, [r, g, b]: [u8; 3], out: &mut String) {
    use std::fmt::Write;
    if !text.is_empty() {
        let _ = write!(out, "\x1b[38;2;{r};{g};{b}m{text}\x1b[0m");
    }
}

/// Paint *text* in one hex color ("#rrggbb") directly into *out*.
pub(crate) fn paint_hex_into(text: &str, fg: &str, out: &mut String) {
    paint_rgb_into(text, channels_u8(fg), out);
}

pub fn is_dark(p: &Palette) -> bool {
    if p.text == DARK.text {
        true
    } else if p.text == LIGHT.text {
        false
    } else {
        oklch(p.text).0 > 0.6
    }
}

fn ease(u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    u * u * (3.0 - 2.0 * u)
}

/// How many cells the footer's bar gets in a footer this wide (0: no room for a bar).
pub fn bar_width(columns: usize, kind: &str) -> usize {
    if columns < 72 {
        return 0;
    }
    match (kind == "wide", columns) {
        (true, ..90) => 16,
        (true, ..100) => 24,
        (true, ..140) => 40,
        (true, _) => 48,
        (false, ..90) => 12,
        (false, ..100) => 16,
        (false, ..140) => 24,
        (false, _) => 32,
    }
}

/// A character cell: what it shows and in which colours ("#rrggbb", as Python's cells hold them).
#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    pub ch: char,
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub bold: bool,
}

impl Cell {
    pub fn blank() -> Cell {
        Cell { ch: ' ', fg: None, bg: None, bold: false }
    }

    pub fn fg(ch: char, fg: impl Into<String>) -> Cell {
        Cell { ch, fg: Some(fg.into()), bg: None, bold: false }
    }

    pub fn bold(ch: char, fg: impl Into<String>, bold: bool) -> Cell {
        Cell { ch, fg: Some(fg.into()), bg: None, bold }
    }

    /// The cell's style as prompt_toolkit's style string (Python's `Cell.style`).
    pub fn style(&self) -> String {
        let fg = self.fg.as_ref().map(|c| format!("fg:{c}"));
        let bg = self.bg.as_ref().map(|c| format!("bg:{c}"));
        [fg, bg, self.bold.then(|| "bold".to_string())].into_iter().flatten().collect::<Vec<_>>().join(" ")
    }

    /// The terminal code that draws the cell in its colours ("" for none).
    pub fn sgr(&self) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        if self.bold {
            out.push('1');
        }
        if let Some(c) = self.fg.as_deref() {
            if !out.is_empty() {
                out.push(';');
            }
            let [r, g, b] = channels_u8(c);
            let _ = write!(out, "38;2;{r};{g};{b}");
        }
        if let Some(c) = self.bg.as_deref() {
            if !out.is_empty() {
                out.push(';');
            }
            let [r, g, b] = channels_u8(c);
            let _ = write!(out, "48;2;{r};{g};{b}");
        }
        out
    }
}

/// *cells* as text for the terminal, each run of one style painted once.
pub fn paint(cells: &[Cell]) -> String {
    use std::fmt::Write;
    let same_hex = |a: Option<&str>, b: Option<&str>| match (a, b) {
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y) || channels_u8(x) == channels_u8(y),
        (None, None) => true,
        _ => false,
    };
    let same = |a: &Cell, b: &Cell| {
        a.bold == b.bold && same_hex(a.fg.as_deref(), b.fg.as_deref()) && same_hex(a.bg.as_deref(), b.bg.as_deref())
    };
    let mut out = String::with_capacity(cells.len() * 2);
    let mut i = 0;
    while i < cells.len() {
        let head = &cells[i];
        let start = i;
        i += 1;
        while i < cells.len() && same(head, &cells[i]) {
            i += 1;
        }
        let styled = head.bold || head.fg.is_some() || head.bg.is_some();
        if styled {
            out.push_str("\x1b[");
            let mut sep = false;
            if head.bold {
                out.push('1');
                sep = true;
            }
            if let Some(fg) = head.fg.as_deref() {
                if sep {
                    out.push(';');
                }
                let [r, g, b] = channels_u8(fg);
                let _ = write!(out, "38;2;{r};{g};{b}");
                sep = true;
            }
            if let Some(bg) = head.bg.as_deref() {
                if sep {
                    out.push(';');
                }
                let [r, g, b] = channels_u8(bg);
                let _ = write!(out, "48;2;{r};{g};{b}");
            }
            out.push('m');
            for cell in &cells[start..i] {
                out.push(cell.ch);
            }
            out.push_str("\x1b[0m");
        } else {
            for cell in &cells[start..i] {
                out.push(cell.ch);
            }
        }
    }
    out
}

/// One context edit, from the share of the window in use before it to the share after (0..1). `note` follows the
/// label once it lands, e.g. "48.2K → ≈9.6K tokens (-80%)"; `by_model` is false when the person edited it.
#[derive(Debug)]
pub struct Slam {
    a: f64,
    b: f64,
    note: String,
    /// The label while the edit is under way, and the one it lands on.
    pub doing: &'static str,
    pub done_label: &'static str,
    t0: f64,
    /// (columns per frame, rows per frame, life, delay)
    sparks: Vec<(f64, f64, f64, f64)>,
    top_speed: f64,
}

impl Slam {
    /// *start*: when it starts on the `mono` clock, None for now.
    pub fn new(before: f64, after: f64, note: &str, start: Option<f64>, by_model: bool) -> Slam {
        let (doing, done_label) = if by_model {
            ("The model is editing its own context", "The model edited its own context")
        } else {
            ("Loading your edited context", "You edited the context")
        };
        let mut rnd = Random::new(44);
        let mut sparks = vec![];
        for _ in 0..24 {
            let ang = (rnd.random() * 360.0).to_radians();
            let v = 0.5 + rnd.random() * 1.2;
            let life = 14.0 + rnd.random() * 16.0;
            sparks.push((ang.cos() * v * 1.3, ang.sin() * v * 0.22, life, rnd.random() * 3.0));
        }
        let mut slam = Slam {
            a: before.clamp(0.0, 1.0) * 100.0,
            b: after.clamp(0.0, 1.0) * 100.0,
            note: note.to_string(),
            doing,
            done_label,
            t0: start.unwrap_or_else(mono),
            sparks,
            top_speed: 0.0,
        };
        let top = (GO as i64..=HIT as i64)
            .map(|f| (slam.edge(f as f64) - slam.edge(f as f64 - 1.0)).abs())
            .fold(f64::NEG_INFINITY, f64::max);
        slam.top_speed = if top == 0.0 { 1.0 } else { top };
        slam
    }

    /// Frames since the bar started moving up: travel, wait, slam, hold and travel back.
    pub fn clock(&self, now: Option<f64>) -> f64 {
        (now.unwrap_or_else(mono) - self.t0) * FPS
    }

    pub fn done(&self, now: Option<f64>) -> bool {
        self.clock(now) >= TOTAL
    }

    /// The result line, cell for cell as the scrollback prints it once the stage closes.
    pub fn line(&self, p: &Palette) -> Vec<Cell> {
        let mut cells = vec![Cell::blank(), Cell::fg('◆', p.text), Cell::blank()];
        cells.extend(self.done_label.chars().map(|ch| Cell::bold(ch, p.text, true)));
        if !self.note.is_empty() {
            cells.extend(" · ".chars().map(|ch| Cell::fg(ch, p.dim)));
            cells.extend(self.note.chars().map(|ch| Cell::fg(ch, p.text)));
        }
        cells
    }

    /// Where the bar ends at slam frame f (travel excluded), in percent.
    pub fn edge(&self, f: f64) -> f64 {
        if f < ARM {
            return self.a;
        }
        let pull = 2.5f64.min((100.0 - self.a) / 2.0);
        if f < GO {
            return self.a + pull * (1.0 - (1.0 - (f - ARM) / (GO - ARM)).powf(3.0));
        }
        if f < HIT {
            return self.a + pull + (self.b - self.a - pull) * ((f - GO) / (HIT - GO)).powf(4.0);
        }
        let t = f - HIT;
        0.0f64.max(self.b + 2.6 * (-t / 5.0).exp() * (t * 0.8).sin())
    }
}

/// The colour at t (0..1) along *stops*, which are spread evenly.
pub fn ramp(stops: &[&str], t: f64) -> String {
    let t = t.clamp(0.0, 1.0) * (stops.len() - 1) as f64;
    let i = (t as usize).min(stops.len() - 2);
    blend(stops[i], stops[i + 1], t - i as f64)
}

/// The fill of cell k of an n-cell bar: the accent, the same in every cell. The logo's spectrum is kept for the mark
/// in the welcome; a bar that is on screen all day stays one calm colour.
fn gradient(p: &Palette) -> String {
    p.accent.to_lowercase() // as blend() writes colours, which is what cells hold
}

/// The slam's light on a bar: heat whitens the fill toward its end, head the end itself, trail lights cells behind a
/// moving edge, glint the cells around it at impact, afterglow the cells the edit freed (up to `freed`).
#[derive(Debug, Clone, Copy, Default)]
pub struct Light {
    pub heat: f64,
    pub head: f64,
    pub trail: f64,
    pub glint: f64,
    pub afterglow: f64,
    pub freed: f64,
}

/// n cells filled to pct percent with the gradient, plus the slam's light. A line ends on a whole cell; a block bar
/// ends to an eighth of a cell, its edge cell split between the fill (foreground of a partial block) and the track
/// (background).
pub fn bar(pct: f64, n: usize, p: &Palette, light: Light, kind: &str) -> Vec<Cell> {
    if kind == "block" {
        return block(pct, n, p, light);
    }
    let Light { heat, head, trail, glint, afterglow, freed } = light;
    let (fill, nf) = (gradient(p), n as f64);
    let ke = pct / 100.0 * nf;
    let (ek, fr) = ((n as i64 - 1).min(ke as i64), ke - (ke as i64) as f64);
    // any use at all shows one cell
    let last = (if fr >= 0.5 || ke >= nf { ek } else { ek - 1 }).max(if pct >= 0.5 { 0 } else { -1 });
    let mut cells = Vec::with_capacity(n);
    for k in 0..n {
        let kf = k as f64;
        if k as i64 <= last {
            // the bar always ends on a whole cell
            let mut c = if heat == 0.0 {
                fill.clone()
            } else {
                let toward = ((kf + 0.5) / ke.max(1.0)).min(1.0);
                blend(&fill, WHITE, heat * (0.2 + 0.65 * toward * toward))
            };
            if k as i64 == last && head > 0.02 {
                c = blend(&c, WHITE, head);
            }
            cells.push(Cell::fg('━', c));
            continue;
        }
        let (mut c, d) = (p.rule.to_string(), kf + 0.5 - ke);
        if trail > 0.5 && d < trail {
            c = blend(&c, &blend(&fill, WHITE, 0.55 + heat * 0.4), (1.0 - d / trail).powf(1.1));
        } else if afterglow > 0.0 && kf < freed {
            c = blend(&c, &fill, 0.4 * afterglow * 0.0f64.max(1.0 - d / 2.0f64.max((freed - ke) * 0.7)));
        }
        cells.push(Cell::fg('━', c));
    }
    if glint > 0.05 {
        for (k, cell) in cells.iter_mut().enumerate() {
            let g = glint * 0.0f64.max(1.0 - (k as f64 + 0.5 - ke).abs() / 4.0);
            if let Some(fg) = cell.fg.as_ref().filter(|_| g > 0.05) {
                cell.fg = Some(blend(fg, WHITE, g));
            }
        }
    }
    cells
}

fn block(pct: f64, n: usize, p: &Palette, light: Light) -> Vec<Cell> {
    let Light { heat, head, trail, glint, afterglow, freed } = light;
    let (gradient, nf) = (gradient(p), n as f64);
    let ke = (pct / 100.0 * nf).max(if pct > 0.25 { 1.0 / 8.0 } else { 0.0 }); // any use at all shows a sliver
    let edge = 0.max((n as i64 - 1).min(ke.ceil() as i64 - 1));
    let mut cells = Vec::with_capacity(n);
    for k in 0..n {
        let kf = k as f64;
        let toward = ((kf + 0.5) / ke.max(1.0)).min(1.0);
        let mut fill = blend(&gradient, WHITE, heat * (0.2 + 0.65 * toward * toward));
        if k as i64 == edge && head > 0.02 {
            fill = blend(&fill, WHITE, head);
        }
        let g = glint * 0.0f64.max(1.0 - (kf + 0.5 - ke).abs() / 4.0);
        if g > 0.05 {
            fill = blend(&fill, WHITE, g);
        }
        let (mut track, d) = (p.rule.to_string(), kf + 0.5 - ke);
        if trail > 0.5 && 0.0 < d && d < trail {
            track = blend(&track, &blend(&gradient, WHITE, 0.55 + heat * 0.4), (1.0 - d / trail).powf(1.1));
        } else if afterglow > 0.0 && kf < freed && d > 0.0 {
            track = blend(&track, &gradient, 0.4 * afterglow * 0.0f64.max(1.0 - d / 2.0f64.max((freed - ke) * 0.7)));
        }
        let eighths = pyround((ke - kf).clamp(0.0, 1.0) * 8.0);
        cells.push(match eighths {
            8.. => Cell::fg('█', fill),
            ..=0 => Cell::fg('█', track),
            e => Cell { ch: PARTS[e as usize], fg: Some(fill), bg: Some(track), bold: false },
        });
    }
    cells
}

/// The footer's bar at rest, then a space and the percentage.
pub fn footer(level: f64, n: usize, p: &Palette, kind: &str) -> Vec<Cell> {
    let mut cells = bar(level * 100.0, n, p, Light::default(), kind);
    cells.push(Cell::blank());
    cells.extend(format!("{:>3}%", pyround(level * 100.0)).chars().map(|ch| Cell::fg(ch, p.dim)));
    cells
}

/// The rows between the activity line and the input while a slam plays: sparks, the label, the bar, sparks.
/// `origin` is (column, cells) of the bar in the footer, where it travels from and back to.
pub fn stage(
    slam: &Slam,
    width: usize,
    p: &Palette,
    origin: (usize, usize),
    now: Option<f64>,
    kind: &str,
) -> Vec<Vec<Cell>> {
    let g = slam.clock(now);
    let f = g - TRAVEL - WAIT; // the slam's own frame; negative while it waits
    let mut rows = vec![vec![Cell::blank(); width]; STAGE_ROWS];
    let (ox, on) = (origin.0 as i64, origin.1 as i64);
    let (tx, tn) = (10i64, on); // slides to the left edge; its length never changes
    let (mut pct, mut light, mut hit) = (slam.a, Light::default(), false);
    let (x, n);
    if g < TRAVEL {
        // rising from the footer
        let u = ease(g / TRAVEL);
        x = pyround(ox as f64 + (tx - ox) as f64 * u);
        n = 4.max(pyround(on as f64 + (tn - on) as f64 * u));
    } else if f < END + HOLD {
        // waiting, slamming, then holding the result
        let ht = f - HIT;
        x = tx;
        n = tn;
        hit = f >= HIT;
        pct = slam.edge(f);
        let span = (slam.a / slam.b.max(0.1) - 1.0).max(0.01);
        let fade = if hit { 0.0f64.max(1.0 - ht / (END - HIT - 6.0)) } else { 1.0 };
        let armed = ((f - ARM) / (GO - ARM)).clamp(0.0, 1.0);
        light.heat = fade
            * if hit {
                (-ht / 14.0).exp()
            } else if f < GO {
                0.12 * armed
            } else {
                0.12f64.max((slam.a / pct.max(slam.b).max(0.1) - 1.0) / span)
            };
        let speed = if hit { 0.0 } else { (slam.edge(f) - slam.edge(f - 1.0)).abs() / slam.top_speed };
        light.head = fade * if hit { (-ht / 5.0).exp() } else { 0.3 * armed + 0.7 * (speed * 1.5).min(1.0) };
        light.trail = (n as f64 * 0.5).min(speed * n as f64 * 0.6);
        light.glint = if hit && ht < 9.0 { (-ht / 2.2).exp() } else { 0.0 };
        light.afterglow = if !hit && f >= GO { 1.0 } else { 0.0 };
    } else {
        // going back down
        let u = ease((g - TRAVEL - WAIT - END - HOLD) / TRAVEL);
        pct = slam.b;
        x = pyround(tx as f64 + (ox - tx) as f64 * u);
        n = 4.max(pyround(tn as f64 + (on - tn) as f64 * u));
    }
    let x = 0.max(x.min(width as i64 - n - 6));
    let mut put = |row: usize, col: i64, cell: Cell| {
        if (0..width as i64).contains(&col) {
            rows[row][col as usize] = cell;
        }
    };

    let dark = is_dark(p);
    let hot_c = if dark { WHITE } else { p.text };
    let label = if f >= HIT {
        // the result line, the diamond flashing white as it lands
        let mut label = slam.line(p);
        label[1] = Cell::bold('◆', blend(p.text, hot_c, (-(f - HIT) / 4.0).exp()), f - HIT < 12.0);
        label
    } else {
        // under way: a breathing diamond, the words shimmering
        let secs = g / FPS;
        let pulse = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * secs / PULSE).cos();
        let ch = ['◇', '◈', '◆'][2.min((pulse * 3.0) as usize)];
        let mark = Cell::bold(ch, blend(p.dim, hot_c, 0.2 + 0.8 * pulse), pulse > 0.66);
        let lit = shimmer(slam.doing.chars().count(), secs, p, dark);
        let mut label = vec![Cell::blank(), mark, Cell::blank()];
        label.extend(slam.doing.chars().zip(lit).map(|(ch, c)| Cell::fg(ch, c)));
        label
    };
    for (i, cell) in label.iter().take(width).enumerate() {
        put(1, i as i64, cell.clone());
    }
    if x >= 8 {
        // the label sits where it sits in the footer
        for (i, ch) in "context".chars().enumerate() {
            put(2, x - 8 + i as i64, Cell::fg(ch, p.dim));
        }
    }
    light.freed = slam.a / 100.0 * n as f64;
    for (i, cell) in bar(pct, n as usize, p, light, kind).into_iter().enumerate() {
        put(2, x + i as i64, cell);
    }
    let number = format!("{:>3}%", pyround(pct));
    let num_color = blend(p.dim, hot_c, light.heat);
    let num_bold = light.heat > 0.3;
    for (i, ch) in number.chars().enumerate() {
        let col = x + n + 1 + i as i64;
        if col < width as i64 {
            put(2, col, Cell::bold(ch, num_color.clone(), num_bold));
        }
    }

    if hit {
        // sparks: round font dots with a short fading tail
        let (ht, tip) = (f - HIT, x as f64 + slam.b / 100.0 * n as f64);
        let mut lit_at: Vec<((i64, i64), (f64, char))> = vec![];
        for &(vx, vy, life, delay) in &slam.sparks {
            let lt = ht - delay;
            if !(0.5..=life).contains(&lt) {
                continue;
            }
            for (back, dim) in [(0.0, 1.0), (1.0, 0.5), (2.0, 0.22)] {
                let u = lt - back;
                if u < 0.0 {
                    continue;
                }
                let k = (1.0 - 0.86f64.powf(u)) / 0.14;
                let (sx, sy) = (tip + vx * k, 2.5 + vy * k + 0.006 * u * u);
                let (cx, cy) = (sx as i64, sy.floor() as i64);
                if !((0..STAGE_ROWS as i64).contains(&cy) && (0..width as i64).contains(&cx)) {
                    continue;
                }
                let lit = (1.0 - lt / life) * dim;
                let frac = sy - cy as f64;
                let glyph = if frac < 0.36 {
                    '˙'
                } else if frac < 0.64 {
                    '·'
                } else {
                    '.'
                };
                match lit_at.iter_mut().find(|(at, _)| *at == (cx, cy)) {
                    Some((_, was)) if lit > was.0 => *was = (lit, glyph),
                    Some(_) => {}
                    None if lit > 0.0 => lit_at.push(((cx, cy), (lit, glyph))),
                    None => {}
                }
            }
        }
        let text_end = label.len() as i64 + 1;
        let spark_base = blend(p.rule, p.accent, 0.4);
        for ((cx, cy), (lit, glyph)) in lit_at {
            let (row, col) = (cy as usize, cx as usize);
            // never between the label's words
            if rows[row][col].ch == ' ' && !(cy == 1 && cx < text_end) {
                let c = blend(&spark_base, &blend(p.accent, hot_c, lit), 0.3 + 0.7 * lit);
                rows[row][col] = Cell::bold(glyph, c, lit > 0.7);
            }
        }
        if ht < 8.0 {
            // the impact shakes the stage by a column
            let r = shake_rand(f as i64 as u64);
            let shake = pyround((r - 0.5) * 3.2 * (-ht / 3.5).exp()).clamp(-1, 1);
            for row in rows.iter_mut() {
                if row.is_empty() {
                    continue;
                }
                if shake > 0 {
                    row.rotate_right(1);
                    row[0] = Cell::blank();
                } else if shake < 0 {
                    row.rotate_left(1);
                    *row.last_mut().unwrap() = Cell::blank();
                }
            }
        }
    }
    rows
}

fn shake_rand(seed: u64) -> f64 {
    static LAST: Mutex<Option<(u64, f64)>> = Mutex::new(None);
    if let Ok(guard) = LAST.lock() {
        if let Some((s, v)) = *guard {
            if s == seed {
                return v;
            }
        }
    }
    let v = Random::new(seed).random();
    if let Ok(mut guard) = LAST.lock() {
        *guard = Some((seed, v));
    }
    v
}

/// Python's `random.Random(seed)`: the Mersenne Twister seeded the way CPython seeds it from an int, so the sparks
/// fly and the stage shakes as they do there.
struct Random {
    mt: [u32; 624],
    i: usize,
}

impl Random {
    fn new(seed: u64) -> Random {
        let key_buf = [seed as u32, (seed >> 32) as u32];
        let key = if seed >> 32 != 0 { &key_buf[..2] } else { &key_buf[..1] };
        let mut mt = [0u32; 624];
        mt[0] = 19650218;
        for i in 1..624 {
            mt[i] = 1812433253u32.wrapping_mul(mt[i - 1] ^ (mt[i - 1] >> 30)).wrapping_add(i as u32);
        }
        let (mut i, mut j) = (1, 0);
        for _ in 0..624.max(key.len()) {
            let prev = mt[i - 1] ^ (mt[i - 1] >> 30);
            mt[i] = (mt[i] ^ prev.wrapping_mul(1664525)).wrapping_add(key[j]).wrapping_add(j as u32);
            (i, j) = (i + 1, j + 1);
            if i >= 624 {
                mt[0] = mt[623];
                i = 1;
            }
            if j >= key.len() {
                j = 0;
            }
        }
        for _ in 0..623 {
            let prev = mt[i - 1] ^ (mt[i - 1] >> 30);
            mt[i] = (mt[i] ^ prev.wrapping_mul(1566083941)).wrapping_sub(i as u32);
            i += 1;
            if i >= 624 {
                mt[0] = mt[623];
                i = 1;
            }
        }
        mt[0] = 0x8000_0000;
        Random { mt, i: 624 }
    }

    fn next_u32(&mut self) -> u32 {
        if self.i >= 624 {
            for k in 0..624 {
                let y = (self.mt[k] & 0x8000_0000) | (self.mt[(k + 1) % 624] & 0x7fff_ffff);
                self.mt[k] = self.mt[(k + 397) % 624] ^ (y >> 1) ^ if y & 1 != 0 { 0x9908_b0df } else { 0 };
            }
            self.i = 0;
        }
        let mut y = self.mt[self.i];
        self.i += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c_5680;
        y ^= (y << 15) & 0xefc6_0000;
        y ^ (y >> 18)
    }

    /// A float in [0, 1) with 53 random bits, as `random.random()` makes it.
    fn random(&mut self) -> f64 {
        let (a, b) = ((self.next_u32() >> 5) as f64, (self.next_u32() >> 6) as f64);
        (a * 67108864.0 + b) * (1.0 / 9007199254740992.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    /// What Python's meter.py computes for the same inputs (scripts/meter_cases.py).
    fn python() -> Value {
        serde_json::from_str(include_str!("../tests/data/meter.json")).unwrap()
    }

    #[test]
    fn the_palette_is_the_one_pythons_style_detect_picks() {
        let py: Value = serde_json::from_str(include_str!("../tests/data/spinner.json")).unwrap();
        for case in py["detect"].as_array().unwrap() {
            let got = palette(case[0].as_str(), case[1].as_str());
            let want = if case[2] == "light" { &LIGHT } else { &DARK };
            assert_eq!((got.accent, got.dim), (want.accent, want.dim), "{case}");
        }
        for (name, p) in [("dark", &DARK), ("light", &LIGHT)] {
            let mine = json!({"accent": p.accent, "text": p.text, "dim": p.dim, "rule": p.rule, "shell": p.shell,
                              "spectrum": p.spectrum});
            assert_eq!(py["palettes"][name], mine, "{name}");
        }
    }

    fn f(v: &Value) -> f64 {
        v.as_f64().unwrap()
    }

    fn s(v: &Value) -> &str {
        v.as_str().unwrap()
    }

    /// The recorded value allows rounding in the final operation.
    fn same(x: f64, recorded: &Value) -> bool {
        let y = f(recorded);
        x == y || (x - y).abs() <= f64::EPSILON * x.abs().max(y.abs())
    }

    // The recorded sin, cos and exp can differ by a last bit across libm implementations, before
    // multiplication and addition. Every rendered cell is still checked exactly.
    fn same_motion(x: f64, recorded: &Value) -> bool {
        same(x, recorded) || x.to_bits().abs_diff(f(recorded).to_bits()) <= 4
    }

    /// Cells as runs of [text, style], neighbours with one style joined, as the recording writes them.
    fn runs(cells: &[Cell]) -> Value {
        let mut out: Vec<(String, String)> = vec![];
        for c in cells {
            match out.last_mut() {
                Some((text, style)) if *style == c.style() => text.push(c.ch),
                _ => out.push((c.ch.to_string(), c.style())),
            }
        }
        Value::from(out.into_iter().map(|(t, st)| vec![t, st]).collect::<Vec<_>>())
    }

    #[test]
    fn colours_blend_tint_and_shimmer_as_in_python() {
        let py = python();
        for case in py["blend"].as_array().unwrap() {
            assert_eq!(blend(s(&case[0]), s(&case[1]), f(&case[2])), s(&case[3]), "{case}");
        }
        for case in py["tint"].as_array().unwrap() {
            assert_eq!(tint(s(&case[0]), s(&case[1]), f(&case[2]), f(&case[3])), s(&case[4]), "{case}");
        }
        for case in py["shimmer"].as_array().unwrap() {
            let want: Vec<&str> = case[2].as_array().unwrap().iter().map(s).collect();
            assert_eq!(shimmer(case[0].as_u64().unwrap() as usize, f(&case[1]), &DARK, true), want, "{case}");
        }
        for case in py["ramp"].as_array().unwrap() {
            assert_eq!(ramp(&DARK.spectrum, f(&case[0])), s(&case[1]), "{case}");
        }
        assert!(is_dark(&DARK));
    }

    #[test]
    fn the_random_numbers_are_pythons() {
        let py = python();
        let mut rnd = Random::new(44);
        for want in py["random44"].as_array().unwrap() {
            let got = rnd.random();
            assert!(same(got, want), "{got} {want}");
        }
        for case in py["random_seeds"].as_array().unwrap() {
            assert!(same(Random::new(case[0].as_u64().unwrap()).random(), &case[1]), "{case}");
        }
    }

    #[test]
    fn the_bar_at_rest_and_lit_as_in_python() {
        let py = python();
        for case in py["bar_width"].as_array().unwrap() {
            assert_eq!(bar_width(case[0].as_u64().unwrap() as usize, s(&case[1])), case[2].as_u64().unwrap() as usize);
        }
        for case in py["footer"].as_array().unwrap() {
            let n = case[1].as_u64().unwrap() as usize;
            assert_eq!(runs(&footer(f(&case[0]), n, &DARK, s(&case[2]))), case[3], "{case}");
        }
        for case in py["bar"].as_array().unwrap() {
            let light = Light {
                heat: f(&case[3]),
                head: f(&case[4]),
                trail: f(&case[5]),
                glint: f(&case[6]),
                afterglow: f(&case[7]),
                freed: f(&case[8]),
            };
            let cells = bar(f(&case[0]), case[1].as_u64().unwrap() as usize, &DARK, light, s(&case[2]));
            assert_eq!(runs(&cells), case[9], "{case}");
        }
    }

    fn slams(py: &Value) -> Vec<Slam> {
        let made =
            |c: &Value| Slam::new(f(&c["before"]), f(&c["after"]), s(&c["note"]), Some(0.0), c["by_model"] == true);
        py["slams"].as_array().unwrap().iter().map(made).collect()
    }

    #[test]
    fn a_slam_moves_its_edge_and_throws_its_sparks_as_in_python() {
        let py = python();
        for (slam, case) in slams(&py).iter().zip(py["slams"].as_array().unwrap()) {
            let sparks = case["sparks"].as_array().unwrap();
            assert_eq!(slam.sparks.len(), sparks.len());
            for (&(x, y, life, offset), want) in slam.sparks.iter().zip(sparks) {
                assert!(same_motion(x, &want[0]) && same_motion(y, &want[1]), "{x} {y} {want}");
                assert!(same(life, &want[2]) && same(offset, &want[3]), "{life} {offset} {want}");
            }
            assert!(same(slam.top_speed, &case["top_speed"]));
            for e in case["edge"].as_array().unwrap() {
                let frame = f(&e[0]);
                let edge = slam.edge(frame);
                let matches = if frame < HIT { same(edge, &e[1]) } else { same_motion(edge, &e[1]) };
                assert!(matches, "frame {frame}: {edge} vs {}", e[1]);
            }
            assert_eq!(runs(&slam.line(&DARK)), case["line"]);
            for d in case["done"].as_array().unwrap() {
                assert_eq!(slam.done(Some(f(&d[0]) / FPS)), d[1] == true);
            }
        }
    }

    #[test]
    fn the_stage_is_drawn_frame_by_frame_as_in_python() {
        let py = python();
        let slams = slams(&py);
        for case in py["stages"].as_array().unwrap() {
            let slam = &slams[case[0].as_u64().unwrap() as usize];
            let (frame, width) = (f(&case[1]), case[2].as_u64().unwrap() as usize);
            let origin = (case[3][0].as_u64().unwrap() as usize, case[3][1].as_u64().unwrap() as usize);
            let rows = stage(slam, width, &DARK, origin, Some(frame / FPS), s(&case[4]));
            let rows: Vec<Value> = rows.iter().map(|r| runs(r)).collect();
            assert_eq!(Value::from(rows), case[5], "slam {} frame {frame} width {width} {}", case[0], case[4]);
        }
    }

    // tests/test_meter.py
    #[test]
    fn slam_pulls_back_then_slams_to_the_new_level_and_settles() {
        let s = Slam::new(0.78, 0.16, "", Some(0.0), true);
        assert!(s.edge(0.0) == 78.0 && s.edge(GO) > 78.0); // the pull-back
        assert!((s.edge(HIT) - 16.0).abs() < 0.01 && (s.edge(END) - 16.0).abs() < 0.3);
        assert!(!s.done(Some((TOTAL - 1.0) / FPS)) && s.done(Some(TOTAL / FPS)));
    }

    #[test]
    fn the_bar_at_rest_and_on_the_stage() {
        let text = |cells: &[Cell]| cells.iter().map(|c| c.ch).collect::<String>();
        let rest = footer(0.25, 20, &DARK, "line");
        assert_eq!(rest.iter().filter(|c| c.ch == '━').count(), 20);
        assert_eq!(text(&rest[rest.len() - 4..]), " 25%");
        let fills: Vec<String> = footer(0.27, 20, &DARK, "line")[..20].iter().map(|c| c.fg.clone().unwrap()).collect();
        assert!(fills[..5].iter().all(|c| *c == gradient(&DARK)) && fills[5..].iter().all(|c| c == DARK.rule));
        assert_eq!(footer(0.01, 20, &DARK, "line")[0].fg.as_deref(), Some(gradient(&DARK).as_str())); // any use shows
        let s = Slam::new(0.78, 0.16, "48.2K → ≈9.6K tokens (-80%)", Some(0.0), true);
        let at = |frame: f64| stage(&s, 80, &DARK, (50, 12), Some(frame / FPS), "line");
        let rows_text = |rows: &[Vec<Cell>]| rows.iter().map(|r| text(r)).collect::<Vec<_>>();
        let rising = rows_text(&at(TRAVEL / 2.0));
        let bar_at = |row: &str| row.chars().position(|c| c == '━').unwrap();
        assert!((11..50).contains(&bar_at(&rising[2])) && rising[2].matches('━').count() == 12); // sliding left
        assert!(rising[1].contains("editing"));
        let slam = TRAVEL + WAIT; // the slam's frame 0
        let waiting = at(TRAVEL + (WAIT / 2.0).floor());
        let line = &rows_text(&waiting)[1];
        assert!(line.starts_with(' ') && "◇◈◆".contains(line.chars().nth(1).unwrap()) && line.contains("is editing"));
        let shades: std::collections::HashSet<_> = waiting[1][3..].iter().map(|c| c.fg.clone()).collect();
        assert!(shades.len() > 3); // the words shimmer
        let lit = waiting[2].iter().filter(|c| c.ch == '━' && c.fg.as_deref().is_some_and(|f| f != DARK.rule)).count();
        assert!((lit as i64 - pyround(0.78 * 12.0)).abs() <= 1); // not yet
        let hit = rows_text(&at(slam + HIT + 4.0));
        assert!(hit[1].contains("edited its own context · 48.2K → ≈9.6K tokens (-80%)") && hit[2].contains("context"));
        assert!(hit.iter().any(|row| row.chars().any(|c| "˙·.".contains(c)))); // sparks around the stage
        assert!(at(slam + HIT + 2.0)[2].iter().all(|c| c.bg.is_none())); // no badge behind the number
        let label: String = hit[2].chars().skip(2).take(7).collect();
        assert!(bar_at(&hit[2]) == 10 && hit[2].matches('━').count() == 12 && label == "context"); // left, same length
        let held = at(slam + END + HOLD - 1.0);
        let line = s.line(&DARK);
        assert_eq!(text(&held[1][..line.len()]), text(&line)); // the line the scrollback gets
        assert_eq!(bar_at(&rows_text(&held)[2]), 10); // still up there
        assert!(!s.done(Some((TOTAL - 1.0) / FPS)) && s.done(Some(TOTAL / FPS)));
        assert!(bar_width(70, "line") == 0 && bar_width(110, "line") == 24);
    }

    // tests/test_terminal.py
    #[test]
    fn the_spectrum_is_for_the_mark_and_the_context_bar_is_one_calm_colour() {
        let stops: Vec<String> = DARK.spectrum.iter().map(|c| c.to_lowercase()).collect();
        let stops: Vec<&str> = stops.iter().map(String::as_str).collect();
        assert_eq!(ramp(&stops, 0.5), blend(stops[3], stops[4], 0.5)); // through every stop, evenly
        assert!(ramp(&stops, -1.0) == stops[0] && ramp(&stops, 2.0) == stops[7]);
        let fg = |cells: &[Cell]| cells.iter().map(|c| c.fg.clone().unwrap()).collect::<std::collections::HashSet<_>>();
        let accent = DARK.accent.to_lowercase();
        assert_eq!(fg(&footer(1.0, 24, &DARK, "line")[..24]), [accent.clone()].into());
        let half = footer(0.5, 24, &DARK, "line");
        assert!(fg(&half[..12]) == [accent].into() && fg(&half[12..24]) == [DARK.rule.to_string()].into());
    }

    #[test]
    fn cells_are_painted_a_run_of_one_style_at_a_time() {
        let cells =
            vec![Cell::fg('a', "#A48BFF"), Cell::fg('b', "#a48bff"), Cell::blank(), Cell::bold('c', "#000000", true)];
        assert_eq!(paint(&cells), "\x1b[38;2;164;139;255mab\x1b[0m \x1b[1;38;2;0;0;0mc\x1b[0m");
    }
}
