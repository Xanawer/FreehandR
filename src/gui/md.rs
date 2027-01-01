//! A reply's Markdown, drawn as the Python page draws it (web/app.css `.say`): 14.5-point text with a line height
//! of 1.68, code in a sentence on a tint, code blocks in a frame with the language and a copy button, tables with a
//! line under each row. `parse` turns the text into blocks; `show` draws them.

use super::theme::{self, Palette};
use super::{icons, math, media};
use eframe::egui;
use egui::text::{LayoutJob, TextFormat};
use egui::{Align, CornerRadius, FontId, Frame, Id, Margin, Sense, Stroke, Ui};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Style {
    pub strong: bool,
    pub emphasis: bool,
    pub strike: bool,
    pub code: bool,
    /// Some(true) for display math, Some(false) for inline math.
    pub math: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub text: String,
    pub style: Style,
    pub link: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// A task list's box: Some(true) when ticked.
    pub checked: Option<bool>,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Paragraph(Vec<Span>),
    Heading(u8, Vec<Span>),
    Code { lang: String, text: String },
    Image { path: String, alt: String },
    List { start: Option<u64>, items: Vec<Item> },
    Quote(Vec<Block>),
    Table { head: Vec<Vec<Span>>, rows: Vec<Vec<Vec<Span>>> },
    Rule,
}

enum Container {
    Blocks(Vec<Block>),
    Item(Option<bool>, Vec<Block>),
    List(Option<u64>, Vec<Item>),
}

/// A table being read: its head cells, its rows, and the row being read.
type TableParts = (Vec<Vec<Span>>, Vec<Vec<Vec<Span>>>, Vec<Vec<Span>>);

#[derive(Default)]
struct Builder<'a> {
    formulas: Vec<&'a str>,
    stack: Vec<Container>,
    spans: Option<Vec<Span>>,
    heading: Option<u8>,
    code: Option<(String, String)>,
    style: Style,
    link: Option<String>,
    table: Option<TableParts>,
    image: Option<(String, String, usize)>,
}

fn external_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https" | "mailto"))
}

impl Builder<'_> {
    fn push(&mut self, block: Block) {
        match self.stack.last_mut() {
            Some(Container::Blocks(b)) | Some(Container::Item(_, b)) => b.push(block),
            _ => {}
        }
    }

    /// A tight list item has its text without a paragraph around it: that text becomes one before a block.
    fn flush(&mut self) {
        if self.heading.is_none() && self.table.is_none() {
            if let Some(spans) = self.spans.take() {
                if !spans.is_empty() {
                    self.push(Block::Paragraph(spans));
                }
            }
        }
    }

    fn text(&mut self, text: &str, code: bool) {
        let style = Style { code, ..self.style };
        let spans = self.spans.get_or_insert_with(Vec::new);
        match spans.last_mut() {
            Some(last) if last.style == style && last.link == self.link => last.text.push_str(text),
            _ => spans.push(Span { text: text.to_string(), style, link: self.link.clone() }),
        }
    }

    fn marked(&mut self, t: &str) {
        let mut start = 0;
        if !self.formulas.is_empty() {
            for (pos, marker) in t.match_indices(math::marker) {
                let Some(&source) = self.formulas.get(math::index(marker.chars().next().unwrap())) else { continue };
                if start < pos {
                    self.text(&t[start..pos], false);
                }
                let style = Style { math: Some(math::parts(source).1), ..self.style };
                let span = Span { text: source.into(), style, link: None };
                self.spans.get_or_insert_with(Vec::new).push(span);
                start = pos + marker.len();
            }
        }
        if start < t.len() {
            self.text(&t[start..], false);
        }
    }

    fn event(&mut self, ev: Event) {
        if let Some((_, alt, depth)) = &mut self.image {
            match ev {
                Event::Text(t) | Event::Code(t) => alt.push_str(&t),
                Event::Start(Tag::Image { .. }) => *depth += 1,
                Event::End(TagEnd::Image) if *depth > 0 => *depth -= 1,
                Event::End(TagEnd::Image) => {
                    let (path, alt, _) = self.image.take().unwrap();
                    if external_url(&path) {
                        let label = if alt.is_empty() { &path } else { &alt };
                        self.link = Some(path.clone());
                        self.text(label, false);
                        self.link = None;
                    } else {
                        self.push(Block::Image { path, alt });
                    }
                }
                _ => {}
            }
            return;
        }
        if let Some((_, code)) = &mut self.code {
            match ev {
                Event::Text(t) => code.push_str(&t),
                Event::End(TagEnd::CodeBlock) => {
                    let (lang, mut text) = self.code.take().unwrap();
                    if text.ends_with('\n') {
                        text.pop();
                    }
                    self.push(Block::Code { lang, text });
                }
                _ => {}
            }
            return;
        }
        match ev {
            Event::Start(tag) => match tag {
                Tag::Image { dest_url, .. } if self.heading.is_none() && self.table.is_none() => {
                    if !external_url(&dest_url) {
                        self.flush();
                    }
                    self.image = Some((dest_url.to_string(), String::new(), 0));
                }
                Tag::Paragraph => {
                    self.flush();
                    self.spans = Some(vec![]);
                }
                Tag::Heading { level, .. } => {
                    self.flush();
                    let n = match level {
                        HeadingLevel::H1 => 1,
                        HeadingLevel::H2 => 2,
                        HeadingLevel::H3 => 3,
                        _ => 4,
                    };
                    self.heading = Some(n);
                    self.spans = Some(vec![]);
                }
                Tag::CodeBlock(kind) => {
                    self.flush();
                    let lang = match kind {
                        CodeBlockKind::Fenced(l) => l.split_whitespace().next().unwrap_or("").to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    self.code = Some((lang, String::new()));
                }
                Tag::List(start) => {
                    self.flush();
                    self.stack.push(Container::List(start, vec![]));
                }
                Tag::Item => self.stack.push(Container::Item(None, vec![])),
                Tag::BlockQuote(_) => {
                    self.flush();
                    self.stack.push(Container::Blocks(vec![]));
                }
                Tag::Table(_) => {
                    self.flush();
                    self.table = Some((vec![], vec![], vec![]));
                }
                Tag::TableCell => self.spans = Some(vec![]),
                Tag::Strong => self.style.strong = true,
                Tag::Emphasis => self.style.emphasis = true,
                Tag::Strikethrough => self.style.strike = true,
                Tag::Link { dest_url, .. } if external_url(&dest_url) => self.link = Some(dest_url.to_string()),
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph => self.flush(),
                TagEnd::Heading(_) => {
                    let spans = self.spans.take().unwrap_or_default();
                    let level = self.heading.take().unwrap_or(4);
                    self.push(Block::Heading(level, spans));
                }
                TagEnd::Item => {
                    self.flush();
                    if let Some(Container::Item(checked, blocks)) = self.stack.pop() {
                        if let Some(Container::List(_, items)) = self.stack.last_mut() {
                            items.push(Item { checked, blocks });
                        }
                    }
                }
                TagEnd::List(_) => {
                    if let Some(Container::List(start, items)) = self.stack.pop() {
                        self.push(Block::List { start, items });
                    }
                }
                TagEnd::BlockQuote(_) => {
                    self.flush();
                    if let Some(Container::Blocks(blocks)) = self.stack.pop() {
                        self.push(Block::Quote(blocks));
                    }
                }
                TagEnd::TableCell => {
                    let cell = self.spans.take().unwrap_or_default();
                    if let Some((_, _, row)) = &mut self.table {
                        row.push(cell);
                    }
                }
                TagEnd::TableHead => {
                    if let Some((head, _, row)) = &mut self.table {
                        *head = std::mem::take(row);
                    }
                }
                TagEnd::TableRow => {
                    if let Some((_, rows, row)) = &mut self.table {
                        rows.push(std::mem::take(row));
                    }
                }
                TagEnd::Table => {
                    if let Some((head, rows, _)) = self.table.take() {
                        self.push(Block::Table { head, rows });
                    }
                }
                TagEnd::Strong => self.style.strong = false,
                TagEnd::Emphasis => self.style.emphasis = false,
                TagEnd::Strikethrough => self.style.strike = false,
                TagEnd::Link => self.link = None,
                _ => {}
            },
            Event::Text(t) => self.marked(&t),
            Event::Html(t) | Event::InlineHtml(t) => self.text(&t, false),
            Event::Code(t) => self.text(&t, true),
            Event::SoftBreak => self.text(" ", false),
            Event::HardBreak => self.text("\n", false),
            Event::Rule => {
                self.flush();
                self.push(Block::Rule);
            }
            Event::TaskListMarker(on) => {
                if let Some(Container::Item(checked, _)) = self.stack.last_mut() {
                    *checked = Some(on);
                }
            }
            _ => {}
        }
    }
}

pub fn parse(text: &str) -> Vec<Block> {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let (text, formulas) = math::protect(text, opts);
    let mut b = Builder { stack: vec![Container::Blocks(vec![])], formulas, ..Default::default() };
    for (ev, range) in Parser::new_ext(&text, opts).into_offset_iter() {
        if let Event::Text(t) = &ev {
            if !b.formulas.is_empty() && t.contains(math::marker) && !text[range].contains(math::marker) {
                b.text(t, false);
                continue;
            }
        }
        b.event(ev);
    }
    b.flush();
    match b.stack.into_iter().next() {
        Some(Container::Blocks(blocks)) => blocks,
        _ => vec![],
    }
}

// ---- drawing ------------------------------------------------------------------------------------------------------

/// The text of a reply: 14.5 points, line height 1.68 (`.say`).
pub const SIZE: f32 = 14.5;
const LINE: f32 = 1.68;

/// How a run of text looks: its size, weight and colour.
#[derive(Clone, Copy)]
pub struct Look {
    pub size: f32,
    pub color: egui::Color32,
    pub weight: u16,
}

fn job(spans: &[Span], look: Look, p: &Palette, width: f32) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = width;
    for s in spans {
        let st = s.style;
        let font = if st.code {
            theme::mono(look.size * 0.88)
        } else if st.strong || look.weight >= 600 {
            theme::font_semibold(look.size)
        } else if look.weight >= 500 {
            theme::font_medium(look.size)
        } else {
            theme::font(look.size)
        };
        let mut f = TextFormat {
            font_id: font,
            color: if s.link.is_some() { p.violet } else { look.color },
            line_height: Some((look.size * LINE).round()),
            italics: st.emphasis,
            valign: Align::Center,
            ..Default::default()
        };
        if st.strike {
            f.strikethrough = Stroke::new(1.0, look.color);
        }
        if st.code {
            f.background = p.code_tint;
            f.background_corner_radius = CornerRadius::same(5);
            f.background_margin = Margin::symmetric(5, 1);
            f.expand_bg = 0.0;
        }
        if s.link.is_some() {
            f.underline = Stroke::new(1.0, p.violet.gamma_multiply(0.35));
        }
        job.append(&s.text, if st.code { 5.0 } else { 0.0 }, f.clone());
        if st.code {
            // room for the background's margin on the right: a thin space with no background of its own
            let room = TextFormat {
                font_id: FontId::proportional(2.0),
                extra_letter_spacing: 4.5,
                line_height: f.line_height,
                valign: f.valign,
                ..Default::default()
            };
            job.append(" ", 0.0, room);
        }
    }
    job
}

fn typeset(ui: &mut Ui, mut spans: &[Span], look: Look, p: &Palette, width: f32) {
    while !spans.is_empty() {
        let n = spans.iter().position(|s| s.style.math == Some(true)).unwrap_or(spans.len());
        let (line, rest) = spans.split_at(n);
        if !line.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                for span in line {
                    if span.style.math.is_some() {
                        media::formula(ui, &span.text, width, look.color);
                    } else {
                        let layout = job(std::slice::from_ref(span), look, p, width);
                        let label = egui::Label::new(layout).wrap().selectable(true);
                        if let Some(url) = &span.link {
                            let r = ui.add(label.sense(Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand);
                            if r.on_hover_text(url).clicked() {
                                ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                            }
                        } else {
                            ui.add(label);
                        }
                    }
                }
            });
        }
        let Some((display, remaining)) = rest.split_first() else { break };
        ui.add_space(8.0);
        ui.vertical_centered(|ui| media::formula(ui, &display.text, width, look.color));
        ui.add_space(8.0);
        spans = remaining;
    }
}

/// A run of text that wraps, with its links clickable. Caches the constructed `Arc<LayoutJob>` across frames
/// while delegating galley shaping to epaint's own font-atlas-aware galley cache.
pub fn text(ui: &mut Ui, spans: &[Span], look: Look) {
    let p = theme::pal(ui);
    let width = ui.available_width();
    if spans.iter().any(|s| s.style.math.is_some()) {
        return typeset(ui, spans, look, &p, width);
    }
    let layout_job = cached_text_job(spans, look, &p, width);
    let galley = ui.fonts_mut(|f| f.layout_job(layout_job));
    let response = ui.add(egui::Label::new(galley.clone()).selectable(true));
    if !spans.iter().any(|s| s.link.is_some()) {
        return;
    }
    let Some(pos) = response.hover_pos() else { return };
    let at = galley.cursor_from_pos(pos - response.rect.min).index.0;
    let mut seen = 0;
    for s in spans {
        let n = s.text.chars().count() + if s.style.code { 1 } else { 0 };
        if at >= seen && at < seen + n {
            if let Some(url) = &s.link {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                if response.clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                }
                response.on_hover_text(url);
            }
            return;
        }
        seen += n;
    }
}

fn cached_text_job(spans: &[Span], look: Look, p: &Palette, width: f32) -> LayoutJob {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::hash::{Hash, Hasher};
    thread_local! {
        static CACHE: RefCell<HashMap<u64, LayoutJob>> = RefCell::new(HashMap::new());
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (spans.len(), look.size.to_bits(), look.color.to_array(), look.weight, width.round().to_bits(), p.dark)
        .hash(&mut h);
    for s in spans {
        s.text.hash(&mut h);
        (s.style.strong, s.style.emphasis, s.style.strike, s.style.code, s.link.is_some()).hash(&mut h);
    }
    let key = h.finish();
    if let Some(hit) = CACHE.with(|cell| cell.borrow().get(&key).cloned()) {
        return hit;
    }
    let built = job(spans, look, p, width);
    CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if map.len() >= 1024 {
            map.clear();
        }
        map.insert(key, built.clone());
    });
    built
}

fn body(p: &Palette) -> Look {
    Look { size: SIZE, color: p.ink, weight: 400 }
}

/// Draw a reply's blocks.
pub fn show(ui: &mut Ui, blocks: &[std::sync::Arc<Block>], chat: &crate::chat::Chat, entry_id: usize, live: bool) {
    let p = theme::pal(ui);
    ui.spacing_mut().item_spacing.y = 0.0;
    let base = Id::unique(("md_entry", entry_id));
    for (i, b) in blocks.iter().enumerate() {
        if i > 0 {
            ui.add_space(gap(b));
        }
        let is_live_tail = live && i + 1 == blocks.len();
        block(ui, b, &p, body(&p), chat, base.with(i), is_live_tail);
    }
}

fn gap(b: &Block) -> f32 {
    match b {
        Block::Heading(..) => 20.0,
        Block::Code { .. } | Block::Table { .. } | Block::Rule => 12.0,
        _ => 10.0,
    }
}

fn block(ui: &mut Ui, b: &Block, p: &Palette, look: Look, chat: &crate::chat::Chat, id: Id, live: bool) {
    match b {
        Block::Paragraph(spans) => text(ui, spans, look),
        Block::Image { path, alt } => super::media::picture(ui, chat, path, alt, false),
        Block::Heading(level, spans) => {
            let size = match level {
                1 => 19.0,
                2 => 17.0,
                3 => 15.5,
                _ => 14.5,
            };
            text(ui, spans, Look { size, color: p.ink, weight: 600 });
        }
        Block::Code { lang, text } => code(ui, lang, text, p, id, live),
        Block::List { start, items } => list(ui, *start, items, p, look, chat, id, live),
        Block::Quote(blocks) => {
            let r = ui.horizontal_top(|ui| {
                ui.add_space(14.0);
                ui.vertical(|ui| {
                    for (i, b) in blocks.iter().enumerate() {
                        if i > 0 {
                            ui.add_space(gap(b));
                        }
                        block(ui, b, p, Look { color: p.muted, ..look }, chat, id.with(("quote", i)), live);
                    }
                });
            });
            let rect = r.response.rect;
            ui.painter().vline(rect.left() + 1.0, rect.y_range(), Stroke::new(2.0, p.hair));
        }
        Block::Table { head, rows } => table(ui, head, rows, p),
        Block::Rule => {
            ui.add_space(6.0);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
            ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0, p.hair));
            ui.add_space(6.0);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn list(
    ui: &mut Ui,
    start: Option<u64>,
    items: &[Item],
    p: &Palette,
    look: Look,
    chat: &crate::chat::Chat,
    id: Id,
    live: bool,
) {
    for (n, item) in items.iter().enumerate() {
        if n > 0 {
            ui.add_space(4.0);
        }
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            let (rect, _) = ui.allocate_exact_size(egui::vec2(24.0, (look.size * LINE).round()), Sense::hover());
            match item.checked {
                Some(on) => {
                    let b = egui::Rect::from_center_size(rect.center() - egui::vec2(2.0, 0.0), egui::vec2(13.0, 13.0));
                    let fill = if on { p.ink } else { egui::Color32::TRANSPARENT };
                    let stroke = Stroke::new(1.5, if on { p.ink } else { p.muted });
                    ui.painter().rect(b, 3.0, fill, stroke, egui::StrokeKind::Inside);
                }
                None => {
                    let mark = match start {
                        Some(s) => format!("{}.", s + n as u64),
                        None => "•".to_string(),
                    };
                    let color = if start.is_some() { p.ink } else { p.muted };
                    ui.painter().text(
                        rect.right_center() - egui::vec2(7.0, 0.0),
                        egui::Align2::RIGHT_CENTER,
                        mark,
                        theme::font(look.size),
                        color,
                    );
                }
            }
            ui.vertical(|ui| {
                for (i, b) in item.blocks.iter().enumerate() {
                    if i > 0 {
                        ui.add_space(6.0);
                    }
                    block(ui, b, p, look, chat, id.with(("item", n, i)), live);
                }
            });
        });
    }
}

/// The words a language reserves, coloured as the page's token roles (`.t-k`), sorted for binary search.
const KEYWORDS: &[&str] = &[
    "False",
    "None",
    "True",
    "and",
    "as",
    "async",
    "await",
    "case",
    "class",
    "const",
    "def",
    "defer",
    "do",
    "done",
    "echo",
    "elif",
    "else",
    "enum",
    "esac",
    "except",
    "export",
    "false",
    "fi",
    "fn",
    "for",
    "from",
    "func",
    "function",
    "go",
    "if",
    "impl",
    "import",
    "in",
    "interface",
    "is",
    "lambda",
    "let",
    "match",
    "mut",
    "not",
    "null",
    "or",
    "package",
    "pub",
    "return",
    "self",
    "struct",
    "then",
    "true",
    "try",
    "type",
    "use",
    "var",
    "while",
    "with",
    "yield",
];

/// A light colouring of code: strings, numbers, comments, keywords and called names.
pub fn highlight(code: &str, p: &Palette, size: f32) -> LayoutJob {
    let mut job = LayoutJob::default();
    let font = theme::mono(size);
    let line_height = Some((size * 1.6).round());
    let mut run_start = 0usize;
    let mut run_color: Option<egui::Color32> = None;
    let flush = |job: &mut LayoutJob, start: usize, end: usize, color: egui::Color32| {
        if start < end {
            job.append(
                &code[start..end],
                0.0,
                TextFormat { font_id: font.clone(), color, line_height, ..Default::default() },
            );
        }
    };
    let bytes = code.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let start = i;
        let b = bytes[i];
        let color = if b == b'#' || (b == b'/' && bytes.get(i + 1) == Some(&b'/')) {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            p.muted
        } else if matches!(b, b'"' | b'\'' | b'`') {
            i += 1;
            while i < bytes.len() && bytes[i] != b && bytes[i] != b'\n' {
                if bytes[i] == b'\\' {
                    i += 1;
                    if i < bytes.len() {
                        // Advance one full UTF-8 char after escape.
                        i += code[i..].chars().next().map_or(1, char::len_utf8);
                    }
                    continue;
                }
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            p.string
        } else if b.is_ascii_digit() {
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_') {
                i += 1;
            }
            p.number
        } else if b.is_ascii_alphabetic() || b == b'_' {
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &code[start..i];
            if KEYWORDS.binary_search(&word).is_ok() {
                p.keyword
            } else if bytes.get(i) == Some(&b'(') {
                p.function
            } else if b.is_ascii_uppercase() {
                p.kind
            } else {
                p.ink
            }
        } else if b >= 0x80 {
            let c = code[i..].chars().next().unwrap();
            if c.is_alphabetic() {
                i += c.len_utf8();
                while let Some(next) = code[i..].chars().next() {
                    if next.is_alphanumeric() || next == '_' {
                        i += next.len_utf8();
                    } else {
                        break;
                    }
                }
                if bytes.get(i) == Some(&b'(') {
                    p.function
                } else if c.is_uppercase() {
                    p.kind
                } else {
                    p.ink
                }
            } else {
                i += c.len_utf8();
                p.ink
            }
        } else {
            i += 1;
            while i < bytes.len()
                && bytes[i] < 0x80
                && !bytes[i].is_ascii_alphanumeric()
                && !matches!(bytes[i], b'_' | b'#' | b'"' | b'\'' | b'`' | b'/')
            {
                i += 1;
            }
            p.ink
        };
        match run_color {
            Some(prev) if prev == color => {}
            Some(prev) => {
                flush(&mut job, run_start, start, prev);
                run_start = start;
                run_color = Some(color);
            }
            None => {
                run_start = start;
                run_color = Some(color);
            }
        }
    }
    if let Some(prev) = run_color {
        flush(&mut job, run_start, bytes.len(), prev);
    }
    job
}

fn cached_code_job(text: &str, p: &Palette, size: f32, live: bool) -> LayoutJob {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::hash::{Hash, Hasher};
    if live {
        // Streaming code blocks change on every chunk; skip inserting transient snapshots into the shared cache.
        let mut job = highlight(text, p, size);
        job.wrap.max_width = f32::INFINITY;
        return job;
    }
    type CodeJobKey = (u64, usize, bool, u32);
    thread_local! {
        static CACHE: RefCell<HashMap<CodeJobKey, LayoutJob>> = RefCell::new(HashMap::new());
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    let key = (h.finish(), text.len(), p.dark, size.to_bits());
    if let Some(hit) = CACHE.with(|cell| cell.borrow().get(&key).cloned()) {
        return hit;
    }
    let mut built = highlight(text, p, size);
    built.wrap.max_width = f32::INFINITY;
    CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if map.len() >= 256 {
            map.clear();
        }
        map.insert(key, built.clone());
    });
    built
}

fn code(ui: &mut Ui, lang: &str, text: &str, p: &Palette, id: Id, live: bool) {
    Frame::new()
        .fill(p.codebg)
        .stroke(Stroke::new(1.0, p.hair))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin { left: 14, right: 12, top: 6, bottom: 12 })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(lang).font(theme::font(11.5)).color(p.faint));
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    let copy = ui.add(icons::image("copy", 14.0, p.faint).sense(Sense::click()));
                    if copy.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if copy.on_hover_text("Copy").clicked() {
                        ui.ctx().copy_text(text.to_string());
                    }
                });
            });
            ui.add_space(4.0);
            egui::ScrollArea::horizontal().id_salt(id.with("code")).show(ui, |ui| {
                let job = cached_code_job(text, p, 12.5, live);
                let galley = ui.fonts_mut(|f| f.layout_job(job));
                ui.add(egui::Label::new(galley).selectable(true).extend());
            });
        });
}

fn table(ui: &mut Ui, head: &[Vec<Span>], rows: &[Vec<Vec<Span>>], p: &Palette) {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::hash::{Hash, Hasher};
    let columns = head.len().max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if columns == 0 {
        return;
    }
    let head_look = Look { size: 12.5, color: p.muted, weight: 600 };
    let cell_look = Look { size: 13.5, color: p.ink, weight: 400 };
    let avail = ui.available_width();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (head.len(), rows.len(), columns, avail.to_bits(), p.dark).hash(&mut h);
    for c in head {
        for s in c {
            s.text.hash(&mut h);
        }
    }
    for r in rows {
        for c in r {
            for s in c {
                s.text.hash(&mut h);
            }
        }
    }
    let key = h.finish();
    thread_local! {
        static WIDTHS: RefCell<HashMap<u64, Vec<f32>>> = RefCell::new(HashMap::new());
    }
    let widths = WIDTHS.with(|cell| cell.borrow().get(&key).cloned()).unwrap_or_else(|| {
        let measure = |ui: &Ui, spans: &[Span], look: Look| {
            ui.fonts_mut(|f| f.layout_job(job(spans, look, p, f32::INFINITY))).size().x
        };
        let mut widths = vec![0.0f32; columns];
        for (i, c) in head.iter().enumerate() {
            widths[i] = widths[i].max(measure(ui, c, head_look));
        }
        for r in rows {
            for (i, c) in r.iter().enumerate().take(columns) {
                widths[i] = widths[i].max(measure(ui, c, cell_look));
            }
        }
        let room = avail - 16.0 * columns as f32;
        let total: f32 = widths.iter().sum();
        if total > room && room > 0.0 {
            let scale = room / total;
            widths.iter_mut().for_each(|w| *w = (*w * scale).max(40.0));
        }
        WIDTHS.with(|cell| {
            let mut map = cell.borrow_mut();
            if map.len() > 128 {
                map.clear();
            }
            map.insert(key, widths.clone());
        });
        widths
    });
    let table_width: f32 = widths.iter().sum::<f32>() + 16.0 * columns as f32;
    let draw_row = |ui: &mut Ui, cells: &[Vec<Span>], look: Look| {
        let r = ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            for (i, w) in widths.iter().enumerate() {
                ui.vertical(|ui| {
                    ui.set_width(*w + 16.0);
                    ui.add_space(6.0);
                    ui.allocate_ui(egui::vec2(*w, 0.0), |ui| {
                        if let Some(c) = cells.get(i) {
                            text(ui, c, look);
                        }
                    });
                    ui.add_space(6.0);
                });
            }
        });
        let y = r.response.rect.bottom();
        let left = r.response.rect.left();
        ui.painter().hline(left..=left + table_width - 16.0, y, Stroke::new(1.0, p.hair));
    };
    draw_row(ui, head, head_look);
    for r in rows {
        draw_row(ui, r, cell_look);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(spans: &[Span]) -> String {
        spans.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn math_precedes_markdown_emphasis_and_table_pipes_and_keeps_source() {
        let b = parse(r"**Use $x_i^2$** and \(\alpha\), `$x$`, then $$\frac{x}{y}$$ &#xe000;.");
        let Block::Paragraph(spans) = &b[0] else { panic!("{b:?}") };
        let math: Vec<_> = spans.iter().filter(|s| s.style.math.is_some()).collect();
        assert_eq!(math.len(), 3);
        assert!(math[0].style.strong && math[0].text == "$x_i^2$");
        assert_eq!(math[1].style.math, Some(false));
        assert_eq!(math[2].style.math, Some(true));
        assert!(plain(spans).ends_with(" \u{e000}."));
        let b = parse("| a | b |\n|---|---|\n| $|x|$ | $P(A | B)$ |\n");
        let Block::Table { rows, .. } = &b[0] else { panic!("{b:?}") };
        assert_eq!(rows[0].len(), 2);
        assert_eq!(plain(&rows[0][0]), "$|x|$");
        assert_eq!(plain(&rows[0][1]), "$P(A | B)$");
    }

    #[test]
    fn web_images_stay_links_and_only_web_or_mail_destinations_can_open_externally() {
        let b = parse("![plot](https://example.org/image.png) [bad](file:///outside) [mail](mailto:a@example.org)");
        let Block::Paragraph(spans) = &b[0] else { panic!("{b:?}") };
        assert_eq!(plain(spans), "plot bad mail");
        let links: Vec<_> = spans.iter().filter_map(|s| s.link.as_deref()).collect();
        assert_eq!(links, ["https://example.org/image.png", "mailto:a@example.org"]);
    }

    #[test]
    fn paragraphs_keep_their_inline_styles() {
        let b = parse("The project has **one module**, `textkit.py`, and [a link](https://x.y).");
        let Block::Paragraph(spans) = &b[0] else { panic!("{b:?}") };
        assert_eq!(plain(spans), "The project has one module, textkit.py, and a link.");
        assert!(spans.iter().any(|s| s.text == "one module" && s.style.strong));
        assert!(spans.iter().any(|s| s.text == "textkit.py" && s.style.code));
        assert!(spans.iter().any(|s| s.text == "a link" && s.link.as_deref() == Some("https://x.y")));
    }

    #[test]
    fn lists_tables_and_code_blocks_are_blocks() {
        let md = "| Function | What |\n| --- | --- |\n| `slugify` | joins |\n\n1. split\n2. return `0`\n\n\
                  ```python\ndef f():\n    pass\n```\n\n- [x] done\n- [ ] not yet\n";
        let b = parse(md);
        let Block::Table { head, rows } = &b[0] else { panic!("{b:?}") };
        assert_eq!(head.iter().map(|c| plain(c)).collect::<Vec<_>>(), ["Function", "What"]);
        assert_eq!(rows.len(), 1);
        let Block::List { start: Some(1), items } = &b[1] else { panic!("{b:?}") };
        assert_eq!(items.len(), 2);
        assert!(matches!(&items[1].blocks[0], Block::Paragraph(s) if plain(s) == "return 0"));
        assert_eq!(b[2], Block::Code { lang: "python".into(), text: "def f():\n    pass".into() });
        let Block::List { start: None, items } = &b[3] else { panic!("{b:?}") };
        assert_eq!(items.iter().map(|i| i.checked).collect::<Vec<_>>(), [Some(true), Some(false)]);
    }

    #[test]
    fn nested_lists_and_quotes_keep_their_shape() {
        let b = parse("- one\n  - inner\n- two\n\n> quoted\n\n---\n# Title");
        let Block::List { items, .. } = &b[0] else { panic!("{b:?}") };
        assert!(matches!(&items[0].blocks[1], Block::List { .. }), "{:?}", items[0]);
        assert!(matches!(&b[1], Block::Quote(q) if matches!(&q[0], Block::Paragraph(s) if plain(s) == "quoted")));
        assert_eq!(b[2], Block::Rule);
        assert!(matches!(&b[3], Block::Heading(1, s) if plain(s) == "Title"));
    }

    #[test]
    fn code_is_coloured_by_role() {
        assert!(KEYWORDS.windows(2).all(|w| w[0] < w[1]));
        let p = theme::palette(false);
        let job = highlight("def word_count(text):\n    return len(\"a b\") # n", &p, 12.5);
        let color_of = |word: &str| {
            let at = job.text.find(word).unwrap();
            job.sections.iter().find(|s| s.byte_range.start.0 <= at && at < s.byte_range.end.0).unwrap().format.color
        };
        assert_eq!(color_of("def"), p.keyword);
        assert_eq!(color_of("word_count"), p.function);
        assert_eq!(color_of("\"a b\""), p.string);
        assert_eq!(color_of("# n"), p.muted);
    }

    #[test]
    fn inline_code_has_one_background_box() {
        let p = theme::palette(true);
        let b = parse("add tests in `test_textkit.py`.");
        let Block::Paragraph(spans) = &b[0] else { panic!("{b:?}") };
        let look = Look { size: SIZE, color: p.ink, weight: 400 };
        let job = job(spans, look, &p, 600.0);
        let boxes = job.sections.iter().filter(|s| s.format.background != egui::Color32::TRANSPARENT).count();
        assert_eq!(boxes, 1, "{:?}", job.sections);
    }

    #[test]
    fn deeply_nested_quotes_and_lists_render_without_id_overflow() {
        let mut quote = Block::Code { lang: "rust".into(), text: "let x = 1;".into() };
        for _ in 0..24 {
            quote = Block::Quote(vec![quote]);
        }
        let mut nested_list = Block::Code { lang: "rust".into(), text: "let y = 2;".into() };
        for _ in 0..24 {
            nested_list = Block::List { start: None, items: vec![Item { checked: None, blocks: vec![nested_list] }] };
        }
        let blocks = vec![std::sync::Arc::new(quote), std::sync::Arc::new(nested_list)];
        let chat = crate::chat::Chat::new_loose(Default::default());
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let mut out = ctx.run_ui(Default::default(), |ui| {
            ui.set_width(600.0);
            show(ui, &blocks, &chat, 7, false);
        });
        out.textures_delta.clear();
    }
}
