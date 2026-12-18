//! The Python window's look: its colours (web/app.css, `:root` and the dark theme), the system font, and the sizes
//! of its controls, applied to egui.

use eframe::egui;
use egui::epaint::text::VariationCoords;
use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Shadow, Stroke, TextStyle, Theme,
    ThemePreference,
};
use std::sync::Arc;

/// The CSS variables of web/app.css, by name.
#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: Color32,
    pub side: Color32,
    pub raised: Color32,
    pub ink: Color32,
    pub soft: Color32,
    pub muted: Color32,
    /// Small text on the page, composer and sidebar, including the selected row.
    pub secondary: Color32,
    pub faint: Color32,
    pub hair: Color32,
    pub hover: Color32,
    pub press: Color32,
    pub violet: Color32,
    pub pink: Color32,
    pub red: Color32,
    pub ok: Color32,
    pub amber: Color32,
    pub codebg: Color32,
    pub select: Color32,
    /// `color-mix(in srgb, var(--ink) 6.5%, transparent)`: the tint behind code in a sentence.
    pub code_tint: Color32,
    pub keyword: Color32,
    pub string: Color32,
    pub number: Color32,
    pub function: Color32,
    pub kind: Color32,
    pub dark: bool,
}

const fn hex(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(r, g, b, (a * 255.0).round() as u8)
}

pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            bg: hex(0x0f0f11),
            side: hex(0x141417),
            raised: hex(0x18181c),
            ink: hex(0xededef),
            soft: hex(0xc9c9cf),
            muted: hex(0x9b9ba4),
            secondary: hex(0xa1a1aa),
            faint: hex(0x6b6b75),
            hair: hex(0x27272d),
            hover: rgba(255, 255, 255, 0.06),
            press: rgba(255, 255, 255, 0.1),
            violet: hex(0xa48bff),
            pink: hex(0xff6f9f),
            red: hex(0xf87171),
            ok: hex(0x4ade80),
            amber: hex(0xeab308),
            codebg: hex(0x151518),
            select: rgba(164, 139, 255, 0.28),
            code_tint: rgba(237, 237, 239, 0.065),
            keyword: hex(0xe5a0cb),
            string: hex(0x8bc7a3),
            number: hex(0xd7b87a),
            function: hex(0xbaa7ed),
            kind: hex(0x89bddd),
            dark,
        }
    } else {
        Palette {
            bg: hex(0xffffff),
            side: hex(0xf7f7f8),
            raised: hex(0xffffff),
            ink: hex(0x18181b),
            soft: hex(0x3f3f46),
            muted: hex(0x71717a),
            secondary: hex(0x60606b),
            faint: hex(0xa1a1aa),
            hair: hex(0xe4e4e7),
            hover: rgba(24, 24, 27, 0.05),
            press: rgba(24, 24, 27, 0.09),
            violet: hex(0x6b3ff2),
            pink: hex(0xd92a5e),
            red: hex(0xdc2626),
            ok: hex(0x16803c),
            amber: hex(0xa16207),
            codebg: hex(0xf6f6f7),
            select: rgba(107, 63, 242, 0.18),
            code_tint: rgba(24, 24, 27, 0.065),
            keyword: hex(0xa33b75),
            string: hex(0x26734d),
            number: hex(0x956218),
            function: hex(0x6550ad),
            kind: hex(0x28618b),
            dark,
        }
    }
}

pub fn pal(ui: &egui::Ui) -> Palette {
    palette(ui.visuals().dark_mode)
}

/// The logo's colours, in order (the CSS `--spectrum`).
pub const SPECTRUM: [Color32; 8] = [
    hex(0xffc42e),
    hex(0xff8a2a),
    hex(0xff4a4a),
    hex(0xff4d8d),
    hex(0xd43dd0),
    hex(0x7a4dff),
    hex(0x3a78ff),
    hex(0x22c3f3),
];

/// Font weights beyond the regular one, as egui font families: the CSS uses 500 and 600.
pub fn medium() -> FontFamily {
    static NAME: std::sync::LazyLock<Arc<str>> = std::sync::LazyLock::new(|| Arc::from("medium"));
    FontFamily::Name(Arc::clone(&NAME))
}

pub fn semibold() -> FontFamily {
    static NAME: std::sync::LazyLock<Arc<str>> = std::sync::LazyLock::new(|| Arc::from("semibold"));
    FontFamily::Name(Arc::clone(&NAME))
}

pub fn font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

pub fn secondary_font() -> FontId {
    font(13.0)
}

pub fn font_medium(size: f32) -> FontId {
    FontId::new(size, medium())
}

pub fn font_semibold(size: f32) -> FontId {
    FontId::new(size, semibold())
}

pub fn mono(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}

/// The system font, as the page's `-apple-system` and `ui-monospace`: SF Pro at the text optical size, at the
/// weights the CSS uses, and SF Mono. Without those files the named weights are egui's own font.
pub fn install_fonts(ctx: &egui::Context) {
    let read = |p: &str| std::fs::read(p).ok().map(Arc::new);
    let weight = |bytes: &Arc<Vec<u8>>, w: f32, text: bool| {
        let mut data = FontData::from_blob(bytes.clone(), 0);
        let mut coords = VariationCoords::new([("wght", w)]);
        if text {
            coords.push("opsz", 17.0);
        }
        data.tweak.coords = coords;
        Arc::new(data)
    };
    let mut defs = FontDefinitions::default();
    let mut proportional = defs.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mut monospace = defs.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();
    let sans = read("/System/Library/Fonts/SFNS.ttf");
    if sans.is_some() {
        // SF Pro covers Latin/UI text; drop bundled Ubuntu-Light to save startup parse and memory.
        proportional.retain(|n| n != "Ubuntu-Light");
        monospace.retain(|n| n != "Ubuntu-Light");
        defs.font_data.remove("Ubuntu-Light");
    }
    for (name, family, w) in
        [("sf-400", FontFamily::Proportional, 400.0), ("sf-500", medium(), 500.0), ("sf-600", semibold(), 600.0)]
    {
        let mut list = proportional.clone();
        if let Some(bytes) = &sans {
            defs.font_data.insert(name.into(), weight(bytes, w, true));
            list.insert(0, name.into());
        }
        defs.families.insert(family, list);
    }
    if let Some(bytes) = read("/System/Library/Fonts/SFNSMono.ttf") {
        monospace.retain(|n| n != "Hack");
        for list in defs.families.values_mut() {
            list.retain(|n| n != "Hack");
        }
        defs.font_data.remove("Hack");
        defs.font_data.insert("sf-mono".into(), weight(&bytes, 400.0, false));
        defs.families.insert(FontFamily::Monospace, [vec!["sf-mono".to_string()], monospace].concat());
    }
    ctx.set_fonts(defs);
}

/// Sizes and colours of the controls, for both themes; *choice* is the `web_theme` setting.
pub fn apply(ctx: &egui::Context, choice: &str) {
    ctx.set_theme(match choice {
        "light" => ThemePreference::Light,
        "system" => ThemePreference::System,
        _ => ThemePreference::Dark,
    });
    for theme in [Theme::Dark, Theme::Light] {
        let p = palette(theme == Theme::Dark);
        ctx.style_mut_of(theme, |s| style(s, &p));
    }
}

fn style(s: &mut egui::Style, p: &Palette) {
    s.text_styles.insert(TextStyle::Body, font(14.0));
    s.text_styles.insert(TextStyle::Button, font(13.0));
    s.text_styles.insert(TextStyle::Small, font(12.0));
    s.text_styles.insert(TextStyle::Heading, font_semibold(17.0));
    s.text_styles.insert(TextStyle::Monospace, mono(12.5));
    s.spacing.item_spacing = egui::vec2(8.0, 4.0);
    s.spacing.button_padding = egui::vec2(12.0, 6.0);
    s.spacing.interact_size.y = 28.0;
    s.spacing.menu_margin = egui::Margin::same(5);
    s.spacing.window_margin = egui::Margin::same(20);
    s.spacing.scroll.bar_width = 6.0;
    s.spacing.scroll.floating = true;
    let v = &mut s.visuals;
    v.dark_mode = p.dark;
    v.override_text_color = None;
    v.panel_fill = p.bg;
    v.window_fill = p.raised;
    v.extreme_bg_color = p.raised;
    v.text_edit_bg_color = Some(p.raised);
    v.faint_bg_color = p.side;
    v.hyperlink_color = p.violet;
    v.warn_fg_color = p.amber;
    v.error_fg_color = p.red;
    v.selection.bg_fill = p.select;
    v.selection.stroke = Stroke::new(1.0, p.ink);
    v.window_stroke = Stroke::new(1.0, p.hair);
    v.window_corner_radius = CornerRadius::same(14);
    v.menu_corner_radius = CornerRadius::same(10);
    let shadow = Color32::from_black_alpha(if p.dark { 115 } else { 20 });
    v.window_shadow = Shadow { offset: [0, 10], blur: 30, spread: 0, color: shadow };
    v.popup_shadow = Shadow { offset: [0, 8], blur: 24, spread: 0, color: shadow };
    v.text_cursor.stroke = Stroke::new(1.5, p.ink);
    v.indent_has_left_vline = false;
    let r = CornerRadius::same(8);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = p.bg;
    w.noninteractive.weak_bg_fill = p.bg;
    w.noninteractive.bg_stroke = Stroke::new(1.0, p.hair);
    w.noninteractive.fg_stroke = Stroke::new(1.0, p.ink);
    w.noninteractive.corner_radius = r;
    w.inactive.bg_fill = p.raised;
    w.inactive.weak_bg_fill = p.raised;
    w.inactive.bg_stroke = Stroke::new(1.0, p.hair);
    w.inactive.fg_stroke = Stroke::new(1.0, p.ink);
    w.inactive.corner_radius = r;
    w.inactive.expansion = 0.0;
    w.hovered.bg_fill = p.hover;
    w.hovered.weak_bg_fill = p.hover;
    w.hovered.bg_stroke = Stroke::new(1.0, p.hair);
    w.hovered.fg_stroke = Stroke::new(1.0, p.ink);
    w.hovered.corner_radius = r;
    w.hovered.expansion = 0.0;
    w.active.bg_fill = p.press;
    w.active.weak_bg_fill = p.press;
    w.active.bg_stroke = Stroke::new(1.0, p.muted);
    w.active.fg_stroke = Stroke::new(1.0, p.ink);
    w.active.corner_radius = r;
    w.active.expansion = 0.0;
    w.open = w.active;
}
