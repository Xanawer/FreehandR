//! The log is rendered on both the input and worker threads. Read the same palette on every redraw.
use crate::meter::{self, Palette};
use crate::rich::{self, ColorSystem};
use std::sync::atomic::{AtomicBool, Ordering};

pub const NAMES: [&str; 3] = ["auto", "dark", "light"];
static LIGHT: AtomicBool = AtomicBool::new(false);
static AUTO: AtomicBool = AtomicBool::new(false);

pub fn current() -> &'static Palette {
    if LIGHT.load(Ordering::Relaxed) {
        &meter::LIGHT
    } else {
        &meter::DARK
    }
}

pub fn auto() -> bool {
    AUTO.load(Ordering::Relaxed)
}

/// Keep the last palette until the terminal actually reports another one.
pub(crate) fn follow() {
    AUTO.store(true, Ordering::Relaxed);
}

pub fn select(setting: &str) {
    AUTO.store(!matches!(setting, "dark" | "light"), Ordering::Relaxed);
    let p = meter::palette(Some(setting), std::env::var("COLORFGBG").ok().as_deref());
    LIGHT.store(!meter::is_dark(p), Ordering::Relaxed);
}

/// OSC 11 replies have one to four hex digits per channel, relative to that channel's own maximum.
fn background(value: &str) -> Option<bool> {
    let mut channels = value.strip_prefix("rgb:")?.split('/');
    let mut next = || {
        let raw = channels.next()?;
        if !(1..=4).contains(&raw.len()) || !raw.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let max = (1u32 << (raw.len() * 4)) - 1;
        Some(u32::from_str_radix(raw, 16).ok()? as f64 / max as f64)
    };
    let light = 0.2126 * next()? + 0.7152 * next()? + 0.0722 * next()? > 0.5;
    channels.next().is_none().then_some(light)
}

pub fn report(value: &str) -> bool {
    background(value).is_some_and(scheme)
}

pub(crate) fn scheme(light: bool) -> bool {
    auto() && LIGHT.swap(light, Ordering::Relaxed) != light
}

struct SgrTable {
    dim: String,
    rule: String,
    block_quote: String,
    link: String,
    shell: String,
    shell_bold: String,
    accent: String,
    accent_bold: String,
    band: String,
    selected: String,
    selected_detail: String,
    search: String,
    search_current: String,
    diff_add: String,
    diff_del: String,
    diff_add_sign: String,
    diff_del_sign: String,
    err: String,
    ok: String,
    warn: String,
    code: String,
    syntax_str: String,
    syntax_num: String,
    syntax_add: String,
    syntax_del: String,
}

impl SgrTable {
    fn build(p: &Palette, system: ColorSystem) -> Self {
        let fg = |hex| rich::fg_codes(hex, system);
        let bg = |hex| rich::background(&fg(hex));
        let on = |face, paper| format!("{};{}", fg(face), bg(paper));
        let dim = fg(p.dim);
        let accent = fg(p.accent);
        let shell = fg(p.shell);
        let selected_detail = on(p.accent, p.band);
        Self {
            block_quote: format!("3;{dim}"),
            link: format!(
                "4;{}",
                fg(match (p.accent == meter::LIGHT.accent, system == ColorSystem::TrueColor) {
                    (true, true) => "#007387",
                    (true, false) => "#005F87",
                    (false, true) => "#0096AF",
                    (false, false) => "#00AFD7",
                })
            ),
            shell_bold: format!("1;{shell}"),
            accent_bold: format!("1;{accent}"),
            selected: format!("1;{selected_detail}"),
            selected_detail,
            search: format!("4;{}", on(p.warn, p.band)),
            search_current: format!("1;4;{}", on(p.band, p.accent)),
            dim,
            rule: fg(p.rule),
            shell,
            accent,
            band: bg(p.band),
            diff_add: bg(p.add_bg),
            diff_del: bg(p.del_bg),
            diff_add_sign: on(p.add, p.add_bg),
            diff_del_sign: on(p.del, p.del_bg),
            err: fg(p.err),
            ok: fg(p.ok),
            warn: fg(p.warn),
            code: fg(p.code),
            syntax_str: fg(p.string),
            syntax_num: fg(p.number),
            syntax_add: fg(p.add),
            syntax_del: fg(p.del),
        }
    }
}

fn table(light: bool, system: ColorSystem) -> &'static SgrTable {
    use std::sync::LazyLock;
    static TABLES: LazyLock<[[SgrTable; 3]; 2]> = LazyLock::new(|| {
        [&meter::DARK, &meter::LIGHT].map(|p| {
            [
                SgrTable::build(p, ColorSystem::Standard),
                SgrTable::build(p, ColorSystem::EightBit),
                SgrTable::build(p, ColorSystem::TrueColor),
            ]
        })
    });
    let s = match system {
        ColorSystem::Standard => 0,
        ColorSystem::EightBit => 1,
        ColorSystem::TrueColor => 2,
    };
    &TABLES[usize::from(light)][s]
}

pub fn sgr(style: &str) -> Option<&'static str> {
    sgr_for(style, ColorSystem::TrueColor)
}

pub(crate) fn sgr_for(style: &str, system: ColorSystem) -> Option<&'static str> {
    let t = table(LIGHT.load(Ordering::Relaxed), system);
    Some(match style {
        "dim" | "markdown.link_url" => &t.dim,
        "rule" | "markdown.hr" | "markdown.table.border" => &t.rule,
        "italic" | "markdown.em" => "3",
        "markdown.h1" => "1;3;4",
        "markdown.block_quote" => &t.block_quote,
        "markdown.link" => &t.link,
        "bold"
        | "title"
        | "diff.file"
        | "markdown.strong"
        | "markdown.table.header"
        | "markdown.h2"
        | "markdown.h3"
        | "markdown.h4"
        | "markdown.h5"
        | "markdown.h6" => "1",
        "shell" => &t.shell,
        "shell.bold" => &t.shell_bold,
        "accent" | "diff.hunk" => &t.accent,
        "accent.bold" => &t.accent_bold,
        "band" => &t.band,
        "selected" => &t.selected,
        "selected.detail" => &t.selected_detail,
        "search" => &t.search,
        "search.current" => &t.search_current,
        "diff.add" => &t.diff_add,
        "diff.del" => &t.diff_del,
        "diff.add.sign" => &t.diff_add_sign,
        "diff.del.sign" => &t.diff_del_sign,
        "err" => &t.err,
        "ok" => &t.ok,
        "warn" => &t.warn,
        "code" | "markdown.code" => &t.code,
        "syntax.str" => &t.syntax_str,
        "syntax.num" => &t.syntax_num,
        "syntax.add" => &t.syntax_add,
        "syntax.del" => &t.syntax_del,
        "markdown.s" => "9",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn markdown_strikes_deleted_text() {
        assert_eq!(sgr_for("markdown.s", ColorSystem::TrueColor), Some("9"));
    }

    #[test]
    fn parse_terminal_background() {
        assert_eq!(background("rgb:0/FF/000"), Some(true));
        assert_eq!(background("rgb:ffff/0000/ffff"), Some(false));
        assert_eq!(background("rgb:80/80/80"), Some(true));
        assert_eq!(background("rgb:7f/7F/7f"), Some(false));
        for bad in ["rgb:0/0", "rgb:0/0/0/0", "rgb:+f/F/00", "rgb:/00/0000", "rgb:0/ff/FFFFF", "00/00/00"] {
            assert_eq!(background(bad), None);
        }
    }
}
