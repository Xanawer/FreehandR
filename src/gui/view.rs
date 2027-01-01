//! The conversation and the composer under it, as the Python page draws them (web/app.css: `.you`, `.turn`,
//! `.step`, `.say`, `#composer`).

use super::model_preferences::PickerPreferences;
use super::theme::{self, Palette};
use super::{context, icons};
use super::{md, media};
use crate::chat::Chat;
use crate::conversation::{Entry, Step, Work};
use eframe::egui;
use egui::text::{LayoutJob, TextFormat, TextWrapping};
use egui::{
    Align, Color32, CornerRadius, Frame, Id, Key, KeyboardShortcut, Margin, Modifiers, Rect, RichText, ScrollArea,
    Sense, Stroke, TextEdit, Ui,
};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;

/// The width of the conversation and of the composer (`#log > * { max-width: 760px }`).
pub const COLUMN: f32 = 760.0;

/// What the person asked for, applied by the app after drawing.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Send,
    Attach,
    Stop,
    Model(String),
    Connection(String, String),
    FavoriteModel(String, bool),
    DefaultModel(String),
    Effort(String),
    RefreshModels,
    OpenSettings,
    /// Look inside the model's context, in the side panel.
    Context,
    Fork(PathBuf, usize),
    Rewind(PathBuf, usize),
    /// A new conversation in this folder; None: in no folder.
    WorkIn(Option<PathBuf>),
    AddFolder,
    /// The answers to a request of the model; None skips it.
    Answer(String, Option<Vec<String>>),
}

/// The models the picker offers for one provider.
#[derive(Default)]
pub struct ModelList {
    pub models: Vec<String>,
    pub loading: bool,
    pub error: Option<String>,
}

struct ConvLayout {
    width_bits: u32,
    thinking: String,
    heights: Vec<f32>,
}

struct StreamingMd {
    stream_id: Id,
    prefix_text: String,
    prefix_blocks: Vec<Arc<md::Block>>,
    full_text: String,
    full_blocks: Arc<Vec<Arc<md::Block>>>,
}

/// Strip leading CommonMark container markers (blockquotes and list markers) and indentation.
fn strip_container_markers(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim_start_matches([' ', '\t']);
        if let Some(rest) = trimmed.strip_prefix('>') {
            s = rest;
            continue;
        }
        let bytes = trimmed.as_bytes();
        if matches!(bytes.first(), Some(b'-' | b'*' | b'+')) && bytes.get(1).is_some_and(|&b| b == b' ' || b == b'\t') {
            s = &trimmed[2..];
            continue;
        }
        let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
        if (1..=9).contains(&digits)
            && bytes.get(digits).is_some_and(|&b| b == b'.' || b == b')')
            && bytes.get(digits + 1).is_some_and(|&b| b == b' ' || b == b'\t')
        {
            s = &trimmed[digits + 2..];
            continue;
        }
        return trimmed;
    }
}

fn is_link_ref_def(line: &str) -> bool {
    let inner = strip_container_markers(line);
    let bytes = inner.as_bytes();
    let starts_bracket = bytes.first() == Some(&b'[');
    let mut i = usize::from(starts_bracket);
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'[' {
            return false;
        }
        if bytes[i] == b']' {
            if bytes[i + 1] == b':' {
                return !starts_bracket || i > 1;
            }
            return false;
        }
        i += 1;
    }
    false
}

/// Find the end of the last top-level block boundary (`\n\n`) outside any open code fence so streaming
/// only re-parses the active tail block instead of the entire reply on every chunk.
fn stable_markdown_prefix(text: &str) -> usize {
    if text.len() < 256 {
        return 0;
    }
    let bytes = text.as_bytes();
    let mut fence: Option<(u8, usize)> = None;
    let mut best = 0usize;
    let mut offset = 0usize;
    let mut prev_blank = false;
    for raw_line in text.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        if let Some((ch, min_len)) = fence {
            if indent <= 3 {
                let run = trimmed.bytes().take_while(|&b| b == ch).count();
                if run >= min_len && trimmed[run..].bytes().all(|b| b == b' ' || b == b'\t') {
                    fence = None;
                }
            }
            prev_blank = false;
        } else {
            if is_link_ref_def(line) {
                // Link reference definitions (including inside quotes/lists) can resolve earlier or later links.
                return 0;
            }
            let blank = trimmed.is_empty();
            if prev_blank && !blank && indent == 0 {
                let first = trimmed.as_bytes()[0];
                // Setext underlines and continuation blocks can couple with the immediately preceding block.
                let safe_start = !matches!(first, b'|' | b'>' | b'-' | b'*' | b'+' | b'=' | b'0'..=b'9');
                if safe_start {
                    best = offset;
                }
            }
            if indent <= 3 {
                let first = trimmed.as_bytes().first().copied();
                if matches!(first, Some(b'`' | b'~')) {
                    let ch = first.unwrap();
                    let run = trimmed.bytes().take_while(|&b| b == ch).count();
                    if run >= 3 && (ch == b'~' || !trimmed.as_bytes()[run..].contains(&b'`')) {
                        fence = Some((ch, run));
                    }
                }
            }
            prev_blank = blank;
        }
        offset += raw_line.len();
    }
    if best > 0 && best < bytes.len() {
        best
    } else {
        0
    }
}

fn hash_str(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Check whether *text* contains a reference-link definition (top-level or inside a container) outside fences.
fn has_link_ref_def(text: &str) -> bool {
    let mut fence: Option<(u8, usize)> = None;
    for raw_line in text.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        if let Some((ch, min_len)) = fence {
            if indent <= 3 {
                let run = trimmed.bytes().take_while(|&b| b == ch).count();
                if run >= min_len && trimmed[run..].bytes().all(|b| b == b' ' || b == b'\t') {
                    fence = None;
                }
            }
            continue;
        }
        if is_link_ref_def(line) {
            return true;
        }
        if indent <= 3 {
            if let Some(first @ (b'`' | b'~')) = trimmed.as_bytes().first().copied() {
                let run = trimmed.bytes().take_while(|&b| b == first).count();
                if run >= 3 && (first == b'~' || !trimmed.as_bytes()[run..].contains(&b'`')) {
                    fence = Some((first, run));
                }
            }
        }
    }
    false
}

/// Parsed replies, streaming buffer, and per-entry heights for virtualized scrolling.
#[derive(Default)]
pub struct MdCache {
    blocks: HashMap<u64, Arc<Vec<Arc<md::Block>>>>,
    streaming: Option<StreamingMd>,
    layouts: HashMap<String, ConvLayout>,
}

impl MdCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn parsed(&mut self, stream_id: Id, text: &str, live: bool) -> Arc<Vec<Arc<md::Block>>> {
        if live {
            if let Some(ref mut s) = self.streaming {
                if s.stream_id == stream_id {
                    if s.full_text == text {
                        return s.full_blocks.clone();
                    }
                    let prefix_len = s.prefix_text.len();
                    if prefix_len > 0
                        && text.len() > prefix_len
                        && text.as_bytes().starts_with(s.prefix_text.as_bytes())
                        && !has_link_ref_def(&text[prefix_len..])
                    {
                        let rest = &text[prefix_len..];
                        let extra = stable_markdown_prefix(rest);
                        let tail = if extra > 0 {
                            s.prefix_blocks.extend(md::parse(&rest[..extra]).into_iter().map(Arc::new));
                            s.prefix_text.push_str(&rest[..extra]);
                            &text[s.prefix_text.len()..]
                        } else {
                            rest
                        };
                        let mut all = Vec::with_capacity(s.prefix_blocks.len() + 4);
                        // Only Arc pointer clones for frozen prefix blocks (O(1) per block, zero AST deep clones).
                        all.extend(s.prefix_blocks.iter().cloned());
                        all.extend(md::parse(tail).into_iter().map(Arc::new));
                        let blocks = Arc::new(all);
                        s.full_text.clear();
                        s.full_text.push_str(text);
                        s.full_blocks = blocks.clone();
                        return blocks;
                    }
                }
            }
            let prefix_len = stable_markdown_prefix(text);
            let (prefix_text, prefix_blocks, all) = if prefix_len > 0 {
                let p_blocks: Vec<Arc<md::Block>> = md::parse(&text[..prefix_len]).into_iter().map(Arc::new).collect();
                let mut all = p_blocks.clone();
                all.extend(md::parse(&text[prefix_len..]).into_iter().map(Arc::new));
                (text[..prefix_len].to_owned(), p_blocks, all)
            } else {
                (String::new(), Vec::new(), md::parse(text).into_iter().map(Arc::new).collect())
            };
            let blocks = Arc::new(all);
            self.streaming = Some(StreamingMd {
                stream_id,
                prefix_text,
                prefix_blocks,
                full_text: text.to_owned(),
                full_blocks: blocks.clone(),
            });
            return blocks;
        }
        let key = hash_str(text);
        if let Some(blocks) = self.blocks.get(&key) {
            return blocks.clone();
        }
        if self.blocks.len() > 512 {
            self.blocks.clear();
        }
        let blocks: Arc<Vec<Arc<md::Block>>> = Arc::new(md::parse(text).into_iter().map(Arc::new).collect());
        self.blocks.insert(key, blocks.clone());
        blocks
    }
}

fn estimate_entry(entry: &Entry) -> f32 {
    match entry {
        Entry::User { text, .. } => 56.0 + (text.len() / 70).min(12) as f32 * 22.0,
        Entry::Work(_) => 38.0,
        Entry::Reply(text) => 60.0 + (text.len() / 65).min(40) as f32 * 24.0,
        Entry::Note { .. } => 34.0,
    }
}

/// A centered column of at most COLUMN wide, with *pad* on each side when the room is short.
pub fn column<R>(ui: &mut Ui, pad: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    let width = ui.available_width();
    let inner = COLUMN.min(width - 2.0 * pad).max(200.0);
    let side = ((width - inner) / 2.0).max(0.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(side);
        ui.vertical(|ui| {
            ui.set_width(inner);
            add(ui)
        })
        .inner
    })
    .inner
}

/// A row of text cut to one line with "…".
pub(super) fn line(text: &str, font: egui::FontId, color: Color32, width: f32) -> LayoutJob {
    let mut job = LayoutJob::single_section(text.to_string(), TextFormat::simple(font, color));
    job.wrap = TextWrapping::truncate_at_width(width.max(10.0));
    job
}

/// "18:11": the local time of a moment.
fn clock(t: f64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_opt(t as i64, 0).single().map(|d| d.format("%H:%M").to_string()).unwrap_or_default()
}

pub struct Shown<'a> {
    pub chat: &'a Chat,
    pub thinking: &'a str,
    pub now: f64,
}

pub fn conversation(ui: &mut Ui, s: Shown, cache: &mut MdCache, actions: &mut Vec<Action>) {
    let p = theme::pal(ui);
    let chat = s.chat;
    let key = chat.dir.as_ref().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    let busy = chat.busy();
    let entries = &chat.conv.entries;
    // Precompute per-entry turn index and work end timestamp so virtualized slices stay exact.
    let mut turn_at = Vec::with_capacity(entries.len());
    let mut ended_at = Vec::with_capacity(entries.len());
    let mut turns = 0usize;
    let mut ended: Option<f64> = None;
    for entry in entries {
        match entry {
            Entry::User { queued, shared, .. } => {
                if !queued && !shared {
                    turns += 1;
                }
            }
            Entry::Work(w) => ended = w.ended,
            _ => {}
        }
        turn_at.push(turns);
        ended_at.push(ended);
    }
    ScrollArea::vertical().auto_shrink([false, false]).stick_to_bottom(true).id_salt(("conv", &key)).show_viewport(
        ui,
        |ui, viewport| {
            column(ui, 32.0, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.add_space(20.0);
                let render_entry = |ui: &mut Ui, i: usize, cache: &mut MdCache, actions: &mut Vec<Action>| {
                    let entry = &entries[i];
                    let entry_turns = turn_at[i];
                    let entry_ended = ended_at[i];
                    ui.push_id(i, |ui| match entry {
                        Entry::User { text, queued, shared } => {
                            ui.add_space(if i == 0 { 0.0 } else { 18.0 });
                            let tag = if *queued {
                                Some("Sent while the model worked")
                            } else if *shared {
                                Some("You ran a command and shared its output")
                            } else {
                                None
                            };
                            user(ui, text, tag, *shared, &p);
                            if let Some(pictures) = chat.conv.pictures.get(&i) {
                                ui.add_space(5.);
                                ui.horizontal_wrapped(|ui| {
                                    for file in pictures {
                                        let name = file.file_name().unwrap_or_default().to_string_lossy();
                                        media::picture(ui, chat, &file.to_string_lossy(), &name, true);
                                    }
                                });
                            }
                            let turn =
                                (!busy && !queued && !shared).then_some(entry_turns).and_then(|t| t.checked_sub(1));
                            let target = chat.dir.as_ref().zip(turn);
                            message_actions(ui, text, target, &p, actions);
                            ui.add_space(6.0);
                        }
                        Entry::Work(w) => {
                            work(ui, w, Id::unique(("work", &key, i)), s.thinking, s.now, cache, &p);
                        }
                        Entry::Reply(text) => {
                            ui.add_space(12.0);
                            let live = busy && i + 1 == entries.len();
                            let blocks = cache.parsed(Id::unique(("reply", &key, i)), text, live);
                            md::show(ui, &blocks, chat, i, live);
                            let ends_turn = !matches!(entries.get(i + 1), Some(Entry::Work(_)) | Some(Entry::Reply(_)));
                            if ends_turn && !live {
                                let fork = chat.dir.clone().filter(|_| !busy).zip(entry_turns.checked_sub(1));
                                reply_foot(ui, text, fork, entry_ended, &p, actions);
                            }
                            ui.add_space(12.0);
                        }
                        Entry::Note { text, error } => {
                            ui.add_space(8.0);
                            let color = if *error { p.red } else { p.secondary };
                            ui.add(
                                egui::Label::new(RichText::new(text).font(theme::secondary_font()).color(color)).wrap(),
                            );
                            ui.add_space(8.0);
                        }
                    });
                };
                if entries.len() <= 8 {
                    for i in 0..entries.len() {
                        render_entry(ui, i, cache, actions);
                    }
                } else {
                    let width_bits = ui.available_width().round().to_bits();
                    if cache.layouts.len() > 24 && !cache.layouts.contains_key(&key) {
                        cache.layouts.clear();
                    }
                    let mut heights = {
                        let layout = cache.layouts.entry(key.clone()).or_insert_with(|| ConvLayout {
                            width_bits,
                            thinking: s.thinking.to_owned(),
                            heights: Vec::new(),
                        });
                        if layout.width_bits != width_bits || layout.thinking != s.thinking {
                            layout.width_bits = width_bits;
                            layout.thinking.clear();
                            layout.thinking.push_str(s.thinking);
                            layout.heights.clear();
                        }
                        if layout.heights.len() > entries.len() {
                            layout.heights.truncate(entries.len());
                        }
                        while layout.heights.len() < entries.len() {
                            layout.heights.push(estimate_entry(&entries[layout.heights.len()]));
                        }
                        std::mem::take(&mut layout.heights)
                    };
                    let top_bound = (viewport.min.y - 420.0).max(0.0);
                    let bottom_bound = viewport.max.y + 420.0;
                    let mut y = 20.0;
                    let mut first = 0usize;
                    while first < entries.len() && y + heights[first] < top_bound {
                        y += heights[first];
                        first += 1;
                    }
                    let top_spacer = (y - 20.0).max(0.0);
                    if top_spacer > 0.0 {
                        ui.add_space(top_spacer);
                    }
                    let mut end = first;
                    let mut changed = false;
                    while end < entries.len() && y <= bottom_bound {
                        let before = ui.cursor().top();
                        render_entry(ui, end, cache, actions);
                        let measured = (ui.cursor().top() - before).max(1.0);
                        if (measured - heights[end]).abs() > 1.0 {
                            heights[end] = measured;
                            changed = true;
                        }
                        y += measured;
                        end += 1;
                    }
                    let tail_last = busy && end < entries.len();
                    let skip_end = if tail_last { entries.len() - 1 } else { entries.len() };
                    let bottom_spacer: f32 = heights[end..skip_end].iter().sum();
                    if bottom_spacer > 0.0 {
                        ui.add_space(bottom_spacer);
                    }
                    if tail_last {
                        let last = entries.len() - 1;
                        let before = ui.cursor().top();
                        render_entry(ui, last, cache, actions);
                        let measured = (ui.cursor().top() - before).max(1.0);
                        if (measured - heights[last]).abs() > 1.0 {
                            heights[last] = measured;
                            changed = true;
                        }
                    }
                    if let Some(layout) = cache.layouts.get_mut(&key) {
                        layout.heights = heights;
                    }
                    if changed {
                        ui.ctx().request_repaint();
                    }
                }
                if busy && !matches!(entries.last(), Some(Entry::Work(_))) {
                    let secs = chat.started.map(|t| (s.now - t).max(0.0) as i64).unwrap_or(0);
                    working(ui, &format!("Working · {secs}s"), &p);
                }
                for q in &chat.queued {
                    ui.add_space(18.0);
                    user(ui, q, Some("Waiting for the model's next step"), false, &p);
                }
                if !busy && !chat.status.is_empty() {
                    ui.add_space(10.0);
                    let status = RichText::new(&chat.status).font(theme::secondary_font()).color(p.secondary);
                    ui.add(egui::Label::new(status).wrap());
                }
                ui.add_space(32.0);
            });
        },
    );
}

/// "Working · 12s", a light passing over it (`.working`, `.shimmer`).
fn working(ui: &mut Ui, text: &str, p: &Palette) {
    ui.add_space(14.0);
    let t = ui.input(|i| i.time) as f32;
    let focused = ui.input(|i| i.viewport().focused != Some(false));
    let count = text.chars().count();
    let mut job = LayoutJob::default();
    let at = ((t / 2.4).fract() * 2.0 - 0.5) * count as f32;
    let mut buf = [0u8; 4];
    for (k, c) in text.chars().enumerate() {
        let near = (1.0 - ((k as f32 - at).abs() / 4.0)).clamp(0.0, 1.0);
        let color = p.muted.lerp_to_gamma(p.ink, near);
        job.append(c.encode_utf8(&mut buf), 0.0, TextFormat::simple(theme::font(13.0), color));
    }
    ui.label(job);
    if focused {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(66));
    }
}

/// A person's message (`.you`): the width of the column, on the sidebar's colour.
fn user(ui: &mut Ui, text: &str, tag: Option<&str>, mono: bool, p: &Palette) {
    Frame::new()
        .fill(p.side)
        .stroke(Stroke::new(1.0, if tag.is_some() && !mono { p.faint } else { p.hair }))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some(tag) = tag {
                ui.label(RichText::new(tag).font(theme::secondary_font()).color(p.secondary));
            }
            let mut job = LayoutJob::default();
            job.wrap.max_width = ui.available_width();
            let font = if mono { theme::mono(12.5) } else { theme::font(14.5) };
            let shown = if mono { clip_lines(text, 20) } else { text.to_string() };
            let size = font.size;
            job.append(
                &shown,
                0.0,
                TextFormat {
                    font_id: font,
                    color: p.ink,
                    line_height: Some((size * 1.55).round()),
                    ..Default::default()
                },
            );
            ui.add(egui::Label::new(job).selectable(true));
        });
}

fn clip_lines(text: &str, n: usize) -> String {
    let mut lines = text.lines();
    let mut kept = String::new();
    let mut count = 0usize;
    for line in lines.by_ref() {
        if count < n {
            if count > 0 {
                kept.push('\n');
            }
            kept.push_str(line);
        }
        count += 1;
    }
    if count <= n {
        return text.to_string();
    }
    format!("{kept}\n… {} more lines", count - n)
}

/// A small icon button (`.act`, `.icon`): the icon in *color*, ink and a tint when hovered.
pub fn icon_button(ui: &mut Ui, name: &str, size: f32, box_size: f32, color: Color32, tip: &str) -> egui::Response {
    let p = theme::pal(ui);
    let (rect, r) = ui.allocate_exact_size(egui::vec2(box_size, box_size), Sense::click());
    let hot = r.hovered() || r.has_focus();
    if hot {
        ui.painter().rect_filled(rect, 6.0, p.hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    icons::paint(ui, rect, name, size, if hot { p.ink } else { color });
    if tip.is_empty() {
        r
    } else {
        r.on_hover_text(tip)
    }
}

fn message_actions(ui: &mut Ui, text: &str, turn: Option<(&PathBuf, usize)>, p: &Palette, out: &mut Vec<Action>) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.;
        if icon_button(ui, "copy", 14., 24., p.faint, "Copy the message").clicked() {
            ui.ctx().copy_text(text.to_owned());
        }
        if let Some((dir, n)) = turn {
            if icon_button(ui, "rewind", 15., 24., p.faint, "Go back to before this message").clicked() {
                out.push(Action::Rewind(dir.clone(), n));
            }
        }
    });
}

/// Under a turn's answer (`.say .foot`): copy, fork, and when it was written.
fn reply_foot(
    ui: &mut Ui,
    text: &str,
    fork: Option<(PathBuf, usize)>,
    ended: Option<f64>,
    p: &Palette,
    out: &mut Vec<Action>,
) {
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.add_space(-6.0);
        if icon_button(ui, "copy", 15.0, 25.0, p.faint, "Copy the answer").clicked() {
            ui.ctx().copy_text(text.to_string());
        }
        if let Some((dir, turn)) = fork {
            if icon_button(ui, "branch", 15.0, 25.0, p.faint, "Fork: a new conversation from here").clicked() {
                out.push(Action::Fork(dir, turn));
            }
        }
        if let Some(t) = ended {
            ui.add_space(6.0);
            ui.label(RichText::new(clock(t)).font(theme::secondary_font()).color(p.secondary));
        }
    });
}

/// A turn's work (`.turn`): one line, "Worked for 22s ›", that opens onto its steps. While the model works the
/// steps are shown, with "Working · 3s" under them.
fn work(ui: &mut Ui, w: &Work, id: Id, thinking: &str, now: f64, cache: &mut MdCache, p: &Palette) {
    let running = w.ended.is_none();
    ui.add_space(12.0);
    let mut open = running || ui.ctx().data(|d| d.get_temp::<bool>(id).unwrap_or(false));
    if !running {
        let font = theme::secondary_font();
        let label = w.label(now);
        let galley = ui.fonts_mut(|f| f.layout_no_wrap(label, font, p.secondary));
        let size = egui::vec2(galley.size().x + 18.0, 22.0);
        let (rect, r) = ui.allocate_exact_size(size, Sense::click());
        let color = if r.hovered() { p.ink } else { p.secondary };
        if r.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        ui.painter().galley_with_override_text_color(
            egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.0),
            galley.clone(),
            color,
        );
        let chev = Rect::from_center_size(egui::pos2(rect.right() - 6.0, rect.center().y), egui::vec2(12.0, 12.0));
        icons::paint(ui, chev, if open { "down" } else { "chev" }, 12.0, p.faint);
        if r.clicked() {
            open = !open;
            ui.ctx().data_mut(|d| d.insert_temp(id, open));
        }
    }
    if open {
        ui.add_space(4.0);
        if running {
            steps(ui, w, id, thinking, cache, p);
            let secs = (now - w.started).max(0.0) as i64;
            working(ui, &format!("Working · {secs}s"), p);
        } else {
            ScrollArea::vertical()
                .id_salt(id.with("body"))
                .max_height(320.0)
                .auto_shrink([false, true])
                .show(ui, |ui| steps(ui, w, id, thinking, cache, p));
            ui.add_space(10.0);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
            ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0, p.hair));
            ui.add_space(6.0);
        }
    }
}

fn steps(ui: &mut Ui, w: &Work, id: Id, thinking: &str, cache: &mut MdCache, p: &Palette) {
    let mut dots: Vec<egui::Pos2> = vec![];
    let running = w.ended.is_none();
    for (k, step) in w.steps.iter().enumerate() {
        ui.push_id(k, |ui| match step {
            Step::Thought { title, body } => {
                if thinking == "off" || (title.is_empty() && body.is_empty()) {
                    return;
                }
                ui.add_space(4.0);
                ui.horizontal_top(|ui| {
                    ui.add_space(18.0);
                    ui.vertical(|ui| {
                        if !title.is_empty() {
                            ui.label(RichText::new(title).font(theme::font_medium(13.0)).color(p.soft));
                        }
                        if thinking == "full" && !body.is_empty() {
                            let look = md::Look { size: 13.5, color: p.muted, weight: 400 };
                            let live = running && k + 1 == w.steps.len();
                            let blocks = cache.parsed(Id::unique(("thought", id, k)), body, live);
                            for b in blocks.iter() {
                                if let md::Block::Paragraph(spans) = b.as_ref() {
                                    md::text(ui, spans, look);
                                }
                            }
                        }
                    });
                });
                ui.add_space(4.0);
            }
            Step::Command { description, command, output, status } => {
                if let Some(dot) = command_step(ui, description, command, output, status.as_deref(), id.with(k), p) {
                    dots.push(dot);
                }
            }
            Step::Event { text, warn } => {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add_space(18.0);
                    let color = if *warn { p.amber } else { p.secondary };
                    ui.add(egui::Label::new(RichText::new(text).font(theme::secondary_font()).color(color)).wrap());
                });
                ui.add_space(4.0);
            }
        });
    }
    // the thread from one dot's lower edge to the next one's upper edge
    for pair in dots.windows(2) {
        let x = pair[0].x;
        ui.painter().vline(x, (pair[0].y + 5.0)..=(pair[1].y - 5.0), Stroke::new(1.0, p.hair));
    }
}

/// A command (`.step`): a dot, what it does, its time; opened, the command and its output.
fn command_step(
    ui: &mut Ui,
    description: &str,
    command: &str,
    output: &str,
    status: Option<&str>,
    id: Id,
    p: &Palette,
) -> Option<egui::Pos2> {
    let running = status.is_none();
    let failed = status.is_some_and(|s| !s.is_empty() && !s.starts_with("exit 0"));
    let mut open = ui.ctx().data(|d| d.get_temp::<bool>(id).unwrap_or(false));
    ui.add_space(2.0);
    let width = ui.available_width();
    let (rect, r) = ui.allocate_exact_size(egui::vec2(width, 24.0), Sense::click());
    let hot = r.hovered();
    if hot {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let dot = egui::pos2(rect.left() + 3.5, rect.center().y);
    let painter = ui.painter();
    if running {
        let t = ui.input(|i| i.time) as f32;
        let focused = ui.input(|i| i.viewport().focused != Some(false));
        let alpha = 0.35 + 0.65 * (0.5 + 0.5 * (t * std::f32::consts::TAU / 1.2).cos());
        painter.circle_filled(dot, 4.25, p.pink.gamma_multiply(alpha));
        if focused {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(66));
        }
    } else if failed {
        painter.circle_filled(dot, 4.25, p.red);
    } else {
        painter.circle(dot, 3.5, p.bg, Stroke::new(1.5, p.faint));
    }
    // the time, or what ended it: "exit 0, 0.1s" shows as "0.1s"
    let shown = match status {
        None => "running".to_string(),
        Some(s) if !failed => s.rsplit(", ").next().unwrap_or(s).to_string(),
        Some(s) => s.to_string(),
    };
    let status_color = if running {
        p.pink
    } else if failed {
        p.red
    } else {
        p.secondary
    };
    let status_galley = ui.fonts_mut(|f| f.layout_no_wrap(shown, theme::secondary_font(), status_color));
    let right = rect.right() - 16.0;
    let sx = right - status_galley.size().x;
    let text_left = rect.left() + 18.0;
    let room = sx - text_left - 10.0;
    let (title, font) = if description.is_empty() {
        (command.lines().next().unwrap_or("").to_string(), theme::mono(12.5))
    } else {
        (description.to_string(), theme::font(13.0))
    };
    let color = if hot { p.ink } else { p.soft };
    let galley = ui.fonts_mut(|f| f.layout_job(line(&title, font, color, room)));
    let painter = ui.painter();
    painter.galley(egui::pos2(text_left, rect.center().y - galley.size().y / 2.0), galley, color);
    painter.galley(egui::pos2(sx, rect.center().y - status_galley.size().y / 2.0), status_galley, status_color);
    let chev = Rect::from_center_size(egui::pos2(rect.right() - 6.0, rect.center().y), egui::vec2(12.0, 12.0));
    icons::paint(ui, chev, if open { "down" } else { "chev" }, 12.0, p.faint);
    if r.clicked() {
        open = !open;
        ui.ctx().data_mut(|d| d.insert_temp(id, open));
    }
    if open {
        ui.horizontal_top(|ui| {
            ui.add_space(18.0);
            ui.vertical(|ui| {
                pre(ui, command, id.with("cmd"), p);
                if !output.is_empty() {
                    pre(ui, output, id.with("out"), p);
                }
            });
        });
    }
    Some(dot)
}

/// Text as the page's `.step pre`: small mono on the code colour, scrolled past 200 points.
fn pre(ui: &mut Ui, text: &str, id: Id, p: &Palette) {
    ui.add_space(2.0);
    Frame::new()
        .fill(p.codebg)
        .stroke(Stroke::new(1.0, p.hair))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if text.len() <= 4096 {
                ScrollArea::vertical().id_salt(id).max_height(200.0).auto_shrink([false, true]).show(ui, |ui| {
                    let mut job = LayoutJob::default();
                    job.wrap.max_width = ui.available_width();
                    job.append(
                        text,
                        0.0,
                        TextFormat {
                            font_id: theme::mono(12.0),
                            color: p.soft,
                            line_height: Some(18.6),
                            ..Default::default()
                        },
                    );
                    ui.add(egui::Label::new(job).selectable(true));
                });
            } else {
                let offsets = cached_line_offsets(text);
                ScrollArea::vertical().id_salt(id).max_height(200.0).auto_shrink([false, true]).show_rows(
                    ui,
                    18.6,
                    offsets.len(),
                    |ui, range| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let font = theme::mono(12.0);
                        for &(start, end) in &offsets[range] {
                            let line = &text[start..end];
                            let shown = if line.is_empty() { " " } else { line };
                            let mut job = LayoutJob::default();
                            job.wrap.max_width = ui.available_width();
                            job.append(
                                shown,
                                0.0,
                                TextFormat {
                                    font_id: font.clone(),
                                    color: p.soft,
                                    line_height: Some(18.6),
                                    ..Default::default()
                                },
                            );
                            ui.add(egui::Label::new(job).selectable(true));
                        }
                    },
                );
            }
        });
    ui.add_space(8.0);
}

pub fn composer_id() -> Id {
    Id::unique("composer")
}

type LineOffsetsMap = HashMap<(u64, usize), Arc<Vec<(usize, usize)>>>;

fn cached_line_offsets(text: &str) -> Arc<Vec<(usize, usize)>> {
    use std::cell::RefCell;
    thread_local! {
        static CACHE: RefCell<LineOffsetsMap> = RefCell::new(HashMap::new());
    }
    let key = (hash_str(text), text.len());
    CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if let Some(hit) = map.get(&key) {
            return Arc::clone(hit);
        }
        if map.len() > 64 {
            map.clear();
        }
        let mut ranges = Vec::new();
        let mut start = 0usize;
        for (i, &b) in text.as_bytes().iter().enumerate() {
            if b == b'\n' {
                ranges.push((start, i));
                start = i + 1;
            }
        }
        ranges.push((start, text.len()));
        let arc = Arc::new(ranges);
        map.insert(key, Arc::clone(&arc));
        arc
    })
}

fn cached_credentials_problem(chat: &Chat) -> Option<String> {
    use std::cell::RefCell;
    use std::time::{Duration, Instant};
    type Key = [String; 5];
    thread_local! {
        static CACHE: RefCell<Option<(Key, Instant, Option<String>)>> = const { RefCell::new(None) };
    }
    let get = |k: &str| chat.cfg.get(k).and_then(serde_json::Value::as_str).unwrap_or_default();
    let key = ["provider", "auth", "auth_source", "api_base", "api_key_env"].map(get);
    CACHE.with(|cell| {
        if let Some((ref ck, at, ref val)) = *cell.borrow() {
            if ck.iter().zip(key).all(|(old, new)| old == new) && at.elapsed() < Duration::from_secs(1) {
                return val.clone();
            }
        }
        let val = chat.credentials_problem();
        *cell.borrow_mut() = Some((key.map(String::from), Instant::now(), val.clone()));
        val
    })
}

/// The model's questions above the message box: one request at a time, with its choices as buttons and a line to type
/// another answer. What is typed stays with the request, also while another conversation is open.
pub fn questions(ui: &mut Ui, chat: &mut Chat, actions: &mut Vec<Action>) {
    let open = chat.questions();
    let Some(request) = open.first() else { return };
    let id = request["id"].as_str().unwrap_or_default().to_string();
    let asked = request["questions"].as_array().cloned().unwrap_or_default();
    let waiting = request["wait"] == true;
    let p = theme::pal(ui);
    let answers = chat.answers(request);
    let text = |t: &str, size: f32, color: Color32| RichText::new(t).font(theme::font(size)).color(color);
    Frame::new()
        .fill(p.raised)
        .stroke(Stroke::new(1.0, p.hair))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let most = (ui.ctx().content_rect().height() * 0.45).max(120.0);
            ScrollArea::vertical().id_salt(("questions", &id)).max_height(most).auto_shrink([false, true]).show(
                ui,
                |ui| {
                    for (i, q) in asked.iter().enumerate() {
                        if i > 0 {
                            ui.add_space(12.0);
                        }
                        ui.label(text(q["title"].as_str().unwrap_or_default(), 14.0, p.ink));
                        ui.add_space(4.0);
                        let options: Vec<_> = q["options"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(serde_json::Value::as_str)
                            .collect();
                        ui.horizontal_wrapped(|ui| {
                            for option in options {
                                let on = answers[i] == option;
                                let chip = egui::Button::new(text(option, 13.0, if on { p.bg } else { p.ink }))
                                    .fill(if on { p.ink } else { p.bg })
                                    .stroke(Stroke::new(1.0, p.hair))
                                    .corner_radius(CornerRadius::same(8))
                                    .wrap();
                                if ui.add(chip).clicked() {
                                    answers[i] = if on { String::new() } else { option.to_string() };
                                }
                            }
                        });
                        ui.add(
                            TextEdit::singleline(&mut answers[i])
                                .id(Id::unique(("answer", &id, i)))
                                .hint_text(text("Type your answer", 13.0, p.secondary))
                                .font(theme::font(13.0))
                                .text_color(p.ink)
                                .desired_width(f32::INFINITY),
                        );
                    }
                },
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let ready = answers.iter().all(|a| !a.trim().is_empty());
                let send = egui::Button::new(text("Send answers", 13.0, p.ink)).corner_radius(CornerRadius::same(8));
                if ui.add_enabled(ready, send).clicked() {
                    actions.push(Action::Answer(id.clone(), Some(answers.clone())));
                }
                let skip = egui::Button::new(text("Skip", 13.0, p.muted)).frame(false);
                if ui.add(skip).clicked() {
                    actions.push(Action::Answer(id.clone(), None));
                }
                let more = open.len() - 1;
                let note = match (waiting, more) {
                    (true, 0) => "The model is waiting for this".to_string(),
                    (false, 0) => "The model goes on meanwhile".to_string(),
                    (_, n) => format!("{n} more after this"),
                };
                ui.label(text(&note, 12.0, p.secondary));
            });
        });
    ui.add_space(8.0);
}

/// The message box (`#composer`) with the model chip and the send / stop button, and the hint under it.
pub fn composer(
    ui: &mut Ui,
    chat: &Chat,
    draft: &mut crate::chat::Draft,
    loading: bool,
    models: &ModelList,
    prefs: PickerPreferences<'_>,
    actions: &mut Vec<Action>,
) {
    let p = theme::pal(ui);
    let busy = chat.busy();
    if let Some(problem) = cached_credentials_problem(chat) {
        Frame::new()
            .fill(p.raised)
            .stroke(Stroke::new(1.0, p.amber.gamma_multiply(0.6)))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    let first = problem.lines().next().unwrap_or("").to_string();
                    ui.label(RichText::new(first).font(theme::font(13.0)).color(p.amber));
                    let link = ui.add(
                        egui::Label::new(RichText::new("Sign in…").font(theme::font(13.0)).color(p.ink).underline())
                            .sense(Sense::click()),
                    );
                    if link.clicked() {
                        actions.push(Action::OpenSettings);
                    }
                });
            });
        ui.add_space(8.0);
    }
    let focused = ui.ctx().memory(|m| m.has_focus(composer_id()));
    let question = chat.suggestion().filter(|_| draft.text.is_empty() && draft.files.is_empty() && !loading);
    Frame::new()
        .fill(p.raised)
        .stroke(Stroke::new(1.0, if focused { p.faint } else { p.hair }))
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin { left: 16, right: 10, top: 14, bottom: 8 })
        .shadow(egui::Shadow { offset: [0, 3], blur: 14, spread: 0, color: Color32::from_black_alpha(9) })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            media::strip(ui, draft, loading);
            let hint = RichText::new(question.unwrap_or("Ask anything, or describe a task")).color(p.secondary);
            let mut max = (ui.ctx().content_rect().height() * 0.4).max(80.0);
            if chat.dir.is_none() {
                // The welcome screen shares its space with the editor. Leave the toolbar and hint visible.
                max = max.min((ui.available_height() - 76.0).max(64.0));
            }
            ScrollArea::vertical().id_salt("composer-scroll").max_height(max).auto_shrink([false, true]).show(
                ui,
                |ui| {
                    let edit = TextEdit::multiline(&mut draft.text)
                        .id(composer_id())
                        .event_filter(egui::EventFilter {
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            tab: question.is_some(),
                            escape: question.is_some(),
                        })
                        .hint_text(hint)
                        .font(theme::font(14.5))
                        .text_color(p.ink)
                        .frame(Frame::new())
                        .margin(Margin { left: 0, right: 6, top: 4, bottom: 14 })
                        .desired_rows(1)
                        .desired_width(f32::INFINITY)
                        .return_key(KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter));
                    let r = ui.add(edit);
                    let enter = r.has_focus()
                        && ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift && !i.modifiers.alt);
                    if enter && !loading && !draft.is_empty() {
                        actions.push(Action::Send);
                    }
                },
            );
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let empty = draft.is_empty() || loading;
                    let stop = busy && (empty || chat.pending_model().is_some());
                    if send_button(ui, stop, empty && !busy, &p) {
                        if stop {
                            actions.push(Action::Stop);
                        } else if !empty {
                            actions.push(Action::Send);
                        }
                    }
                    model_chip(ui, chat, models, prefs, busy, actions, &p);
                    context::meter(ui, chat, actions, &p);
                    if icon_button(ui, "attach", 17., 30., p.muted, "Attach files or images").clicked() {
                        actions.push(Action::Attach);
                    }
                });
            });
        });
    let hint = if question.is_some() {
        "Tab or → accepts · Esc dismisses"
    } else if chat.pending_model().is_some() {
        "Switching after this reply · Esc stops · Your draft stays here"
    } else if busy {
        "Enter sends for the next step · Esc stops · Shift+Enter new line"
    } else {
        "Enter sends · Shift+Enter new line"
    };
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        ui.label(RichText::new(hint).font(theme::secondary_font()).color(p.secondary));
    });
}

pub(super) fn stop_shortcut(ctx: &egui::Context) -> bool {
    !egui::Popup::is_any_open(ctx)
        && ctx.memory(|m| m.top_modal_layer().is_none())
        && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
}

/// The round button (`.round`): an arrow to send, a square to stop; faded while there is nothing to send.
fn send_button(ui: &mut Ui, stop: bool, faded: bool, p: &Palette) -> bool {
    let (rect, r) = ui.allocate_exact_size(egui::vec2(30.0, 30.0), Sense::click());
    let alpha = if faded {
        0.28
    } else if r.hovered() {
        0.85
    } else {
        1.0
    };
    ui.painter().rect_filled(rect, 9.0, p.ink.gamma_multiply(alpha));
    if stop {
        ui.painter().rect_filled(Rect::from_center_size(rect.center(), egui::vec2(8.0, 8.0)), 1.5, p.bg);
    } else {
        icons::paint(ui, rect, "send", 16.0, p.bg);
    }
    if !faded {
        ui.ctx().set_cursor_icon(if r.hovered() { egui::CursorIcon::PointingHand } else { egui::CursorIcon::Default });
    }
    let tip = if stop { "Stop (Esc)" } else { "Send (Enter)" };
    r.on_hover_text(tip).clicked() && !faded
}

/// An effort as the page names it (app.js `effortName`): "Off" for none, "Extra high" for xhigh, otherwise the word
/// with a capital.
fn effort_label(e: &str) -> String {
    match e {
        "none" => return "Off".into(),
        "xhigh" => return "Extra high".into(),
        _ => {}
    }
    let mut c = e.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

fn offered_efforts(effort: &str, offered: &[&'static str]) -> Vec<&'static str> {
    if offered.is_empty() {
        return vec![];
    }
    crate::modelmetadata::LEVELS.iter().copied().filter(|e| offered.contains(e) || *e == effort).collect()
}

/// A popup menu under or over *r*. Not justified: egui would spread a wrapped line's words to both edges.
pub fn menu(r: &egui::Response, p: &Palette) -> egui::Popup<'static> {
    egui::Popup::menu(r).layout(egui::Layout::top_down(Align::Min)).frame(popup_frame(p))
}

/// The model chip (`#model`): the model's icon and name, the effort after it; opens the models panel.
fn model_chip(
    ui: &mut Ui,
    chat: &Chat,
    models: &ModelList,
    prefs: PickerPreferences<'_>,
    busy: bool,
    actions: &mut Vec<Action>,
    p: &Palette,
) {
    let model = chat.model();
    let effort = chat.effort();
    let name = if let Some(next) = chat.pending_model() {
        format!("Next: {}", crate::modelicons::label(next))
    } else {
        prefs.label(&model)
    };
    let name_g = ui.fonts_mut(|f| f.layout_no_wrap(name, theme::font(12.5), p.ink));
    let effort = if chat.pending_model().is_some() { String::new() } else { effort_label(&effort) };
    let effort_g = ui.fonts_mut(|f| f.layout_no_wrap(effort, theme::font(12.5), p.muted));
    let logo = icons::model(chat.pending_model().unwrap_or(&model), 14.0, p.ink);
    let w = 9.0 + logo.as_ref().map_or(0.0, |_| 20.0) + name_g.size().x + 5.0 + effort_g.size().x + 5.0 + 14.0 + 9.0;
    let (rect, r) = ui.allocate_exact_size(egui::vec2(w, 26.0), Sense::click());
    let hot = r.hovered();
    if hot {
        ui.painter().rect_filled(rect, 7.0, p.hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let mut x = rect.left() + 9.0;
    let cy = rect.center().y;
    if let Some(img) = logo {
        img.paint_at(ui, Rect::from_center_size(egui::pos2(x + 7.0, cy), egui::vec2(14.0, 14.0)));
        x += 20.0;
    }
    let (nw, nh) = (name_g.size().x, name_g.size().y);
    ui.painter().galley(egui::pos2(x, cy - nh / 2.0), name_g, p.ink);
    x += nw + 5.0;
    let (ew, eh) = (effort_g.size().x, effort_g.size().y);
    ui.painter().galley(egui::pos2(x, cy - eh / 2.0), effort_g, p.muted);
    x += ew + 5.0;
    icons::paint(ui, Rect::from_center_size(egui::pos2(x + 7.0, cy), egui::vec2(14.0, 14.0)), "down", 14.0, p.faint);
    let tip = prefs.current.map_or_else(|| model.clone(), |c| format!("{} · {model}", c.name));
    let r = r.on_hover_text(if busy { format!("Now: {tip}. Pick a model for the next turn.") } else { tip });
    menu(&r, p)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .align(egui::RectAlign::TOP_END)
        .gap(6.0)
        .width(392.0)
        .show(|ui| models_panel(ui, chat, models, prefs, actions, p));
}

pub fn popup_frame(p: &Palette) -> Frame {
    Frame::new()
        .fill(p.raised)
        .stroke(Stroke::new(1.0, p.hair))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(6))
        .shadow(egui::Shadow {
            offset: [0, 8],
            blur: 24,
            spread: 0,
            color: Color32::from_black_alpha(if p.dark { 115 } else { 20 }),
        })
}

/// Keyboard focus must stand out even on the current (already tinted) row.
pub(super) fn focus_ring(ui: &Ui, r: &egui::Response, p: &Palette) {
    if r.has_focus() {
        ui.painter().rect_stroke(r.rect, 6.0, Stroke::new(1.5, p.violet), egui::StrokeKind::Inside);
    }
}

/// A row of a popup menu (`.pop button`): text and a tint when hovered; the one in use (*on*) in bold, tinted and
/// checked in violet, as the models panel marks the current model.
pub fn menu_row(ui: &mut Ui, text: &str, on: bool, color: Color32) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 28.0), Sense::click());
    paint_menu_row(ui, rect, &r, text, on, color);
    focus_ring(ui, &r, &theme::pal(ui));
    r
}

fn paint_menu_row(ui: &Ui, rect: Rect, r: &egui::Response, text: &str, on: bool, color: Color32) {
    let p = theme::pal(ui);
    if r.hovered() || on {
        ui.painter().rect_filled(rect, 6.0, p.hover);
    }
    let font = if on { theme::font_semibold(13.0) } else { theme::font(13.0) };
    let g = ui.fonts_mut(|f| f.layout_job(line(text, font, color, rect.width() - 40.0)));
    let y = rect.center().y - g.size().y / 2.0;
    ui.painter().galley(egui::pos2(rect.left() + 10.0, y), g, color);
    if on {
        let c = Rect::from_center_size(egui::pos2(rect.right() - 16.0, rect.center().y), egui::vec2(15.0, 15.0));
        icons::paint(ui, c, "check", 15.0, p.violet);
    }
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
}

/// Equal parts side by side on a tint, the chosen one raised (`.seg`); the value clicked, if any.
pub fn segmented<'a>(ui: &mut Ui, value: &str, choices: &[(&'a str, String)], p: &Palette) -> Option<&'a str> {
    let (rect, bar) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 28.0), Sense::hover());
    ui.painter().rect_filled(rect, 8.0, p.hover);
    let inner = rect.shrink(2.0);
    let widths = cell_widths(ui, choices, inner.width());
    let mut picked = None;
    let mut x = inner.left();
    for (i, (v, text)) in choices.iter().enumerate() {
        let cell = Rect::from_min_size(egui::pos2(x, inner.top()), egui::vec2(widths[i], inner.height()));
        x += widths[i] + 2.0;
        // Several settings start with “Off”; identify each cell by its own bar, not its label.
        let r = ui.interact(cell, bar.id.with(i), Sense::click());
        let on = *v == value;
        if on {
            ui.painter().rect_filled(cell.translate(egui::vec2(0.0, 1.0)), 6.0, Color32::from_black_alpha(46));
            ui.painter().rect_filled(cell, 6.0, p.raised);
        }
        let color = if on || r.hovered() { p.ink } else { p.muted };
        ui.painter().text(cell.center(), egui::Align2::CENTER_CENTER, text, theme::font(12.5), color);
        if r.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if r.clicked() && !on {
            picked = Some(*v);
        }
    }
    picked
}

/// The widths of a bar's cells: each its text and some room, the space left shared out equally; when the texts do not
/// fit, each in proportion to its text.
fn cell_widths(ui: &Ui, choices: &[(&str, String)], width: f32) -> Vec<f32> {
    let text: Vec<f32> = choices
        .iter()
        .map(|(_, t)| ui.fonts_mut(|f| f.layout_no_wrap(t.clone(), theme::font(12.5), Color32::WHITE).size().x) + 14.0)
        .collect();
    let room = width - 2.0 * (choices.len() as f32 - 1.0);
    let sum: f32 = text.iter().sum();
    if sum <= room {
        let extra = (room - sum) / choices.len() as f32;
        text.iter().map(|w| w + extra).collect()
    } else {
        text.iter().map(|w| w * room / sum).collect()
    }
}

fn listed_models<'a>(catalog: &'a [String], model: &'a str, prefs: PickerPreferences<'a>, query: &str) -> Vec<&'a str> {
    let mut seen = std::collections::HashSet::new();
    prefs
        .favorites
        .iter()
        .map(String::as_str)
        .chain([model])
        .chain(prefs.default)
        .chain(catalog.iter().map(String::as_str))
        .filter(|m| !m.is_empty() && seen.insert(*m))
        .filter(|m| {
            query.is_empty() || m.to_lowercase().contains(query) || prefs.label(m).to_lowercase().contains(query)
        })
        .collect()
}

fn model_row(
    ui: &mut Ui,
    model: &str,
    selected: bool,
    prefs: PickerPreferences<'_>,
    out: &mut Vec<Action>,
    p: &Palette,
) {
    let favorite = prefs.favorites.iter().any(|m| m == model);
    let default = prefs.default == Some(model);
    let (rect, row) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 28.0), Sense::hover());
    // Keep the three hit areas separate so starring or setting a default never selects the row.
    let star = Rect::from_min_max(egui::pos2(rect.right() - 28.0, rect.top()), rect.right_bottom());
    let button = Rect::from_min_max(star.left_top() - egui::vec2(82.0, 0.0), star.left_bottom());
    let select =
        Rect::from_min_max(rect.min, if prefs.can_set_default { button.left_bottom() } else { star.left_bottom() });
    let response = ui.interact(select, row.id.with("select"), Sense::click());
    let label = prefs.label(model);
    paint_menu_row(ui, select, &response, &label, selected, p.ink);
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, &label));
    if response.on_hover_text(model).clicked() {
        out.push(Action::Model(model.into()));
        ui.close();
    }
    if prefs.can_set_default {
        let button = button.shrink2(egui::vec2(3.0, 3.0));
        let label = if default { "Default" } else { "Set default" };
        let response =
            ui.interact(button, row.id.with("default"), if default { Sense::hover() } else { Sense::click() });
        if default || response.hovered() {
            ui.painter().rect_filled(button, 5.0, p.hover);
        }
        ui.painter().text(
            button.center(),
            egui::Align2::CENTER_CENTER,
            label,
            theme::font(11.5),
            if default { p.violet } else { p.muted },
        );
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, !default, label));
        if response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(if default { "Default for new chats" } else { "Use this model for new chats" })
            .clicked()
        {
            out.push(Action::DefaultModel(model.into()));
        }
    }
    let star = star.shrink(2.0);
    let response = ui.interact(star, row.id.with("favorite"), Sense::click());
    if response.hovered() {
        ui.painter().rect_filled(star, 5.0, p.hover);
    }
    icons::paint(
        ui,
        star,
        if favorite { "starFilled" } else { "star" },
        15.0,
        if favorite { p.amber } else { p.muted },
    );
    let tip = if favorite { "Remove from favorites" } else { "Add to favorites" };
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, favorite, tip));
    if response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tip).clicked() {
        out.push(Action::FavoriteModel(model.into(), !favorite));
    }
}

/// The models panel (`.pop.models`): a search, the models, the effort.
fn models_panel(
    ui: &mut Ui,
    chat: &Chat,
    models: &ModelList,
    prefs: PickerPreferences<'_>,
    out: &mut Vec<Action>,
    p: &Palette,
) {
    let (model, effort) = (&*chat.model(), &*chat.effort());
    let find_id = Id::unique("model-find").with(chat.cfg.get("connection_id").and_then(|v| v.as_str()));
    let switch_id = find_id.with("connections");
    let mut switching = ui.ctx().data(|d| d.get_temp::<bool>(switch_id).unwrap_or(false));
    if !prefs.connections.is_empty() {
        let name = prefs.current.map_or_else(|| chat.provider(), |c| c.name.clone());
        let heading =
            if switching { format!("‹  Back to {name}") } else { format!("{name}  ·  Switch connection  ›") };
        if menu_row(ui, &heading, false, p.violet).clicked() {
            switching = !switching;
            ui.ctx().data_mut(|d| d.insert_temp(switch_id, switching));
        }
        if switching {
            if chat.dir.is_some() {
                ui.label(
                    RichText::new("Choose whether to continue here or start a new chat.")
                        .font(theme::font(12.0))
                        .color(p.muted),
                );
            }
            ScrollArea::vertical().id_salt("connection-list").max_height(280.0).show(ui, |ui| {
                for c in prefs.connections {
                    let selected = prefs.current.is_some_and(|current| current.id == c.id);
                    let label = if c.models.is_empty() {
                        c.name.clone()
                    } else {
                        format!("{}  ·  {} saved", c.name, c.models.len())
                    };
                    if menu_row(ui, &label, selected, p.ink).clicked() {
                        ui.ctx().data_mut(|d| {
                            d.insert_temp(switch_id, false);
                            d.remove::<String>(find_id);
                        });
                        if !selected {
                            out.push(Action::Connection(c.id.clone(), String::new()));
                            ui.close();
                        }
                    }
                }
            });
            return;
        }
    }
    if chat.busy() {
        let note = match chat.pending_model() {
            Some(next) => format!("Next: {next}. Pick the current model to cancel."),
            None => "Your choice takes effect after this reply.".into(),
        };
        ui.label(RichText::new(note).font(theme::font(12.0)).color(p.muted));
    }
    let mut enter = false;
    let mut find = ui.ctx().data(|d| d.get_temp::<String>(find_id).unwrap_or_default());
    Frame::new()
        .fill(p.bg)
        .stroke(Stroke::new(1.0, p.hair))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.spacing_mut().interact_size.y = 16.0;
            let r = ui.add(
                TextEdit::singleline(&mut find)
                    .hint_text(RichText::new("Search models or connections").color(p.faint))
                    .font(theme::font(13.0))
                    .frame(Frame::new())
                    .margin(Margin::ZERO)
                    .desired_width(f32::INFINITY),
            );
            enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !find.trim().is_empty();
        });
    ui.add_space(4.0);
    let q = find.trim().to_lowercase();
    let current_matches = prefs.current.is_some_and(|c| c.name_lower.contains(&q));
    let listed = listed_models(&models.models, model, prefs, if current_matches { "" } else { &q });
    let mut others = Vec::new();
    if !q.is_empty() {
        for c in prefs.connections {
            if prefs.current.is_some_and(|current| current.id == c.id) {
                continue;
            }
            let all = c.name_lower.contains(&q);
            for (idx, m) in c.models.iter().enumerate() {
                if all || c.models_lower[idx].contains(&q) || c.labels_lower[idx].contains(&q) {
                    others.push((c, m));
                }
            }
        }
    }
    if enter {
        // Don't send another connection's exact ID to this one just because it was typed, not clicked.
        if let Some(m) = listed.iter().find(|m| m.to_lowercase() == q) {
            out.push(Action::Model(m.to_string()));
        } else if let Some((c, m)) = others.iter().find(|(_, m)| m.to_lowercase() == q) {
            out.push(Action::Connection(c.id.clone(), m.to_string()));
        } else if let Some(m) = listed.first() {
            out.push(Action::Model(m.to_string()));
        } else if let Some((c, m)) = others.first() {
            out.push(Action::Connection(c.id.clone(), m.to_string()));
        } else {
            out.push(Action::Model(find.trim().to_string()));
        }
        find.clear();
        ui.close();
    }
    let note = |ui: &mut Ui, text: &str, color: Color32| {
        ui.horizontal(|ui| {
            ui.add_space(10.0);
            ui.add(egui::Label::new(RichText::new(text).font(theme::font(12.0)).color(color)).wrap());
        });
        ui.add_space(2.0);
    };
    if models.loading {
        note(ui, "Looking for models…", p.faint);
    }
    if let Some(e) = &models.error {
        note(ui, &clip_lines(e, 3), p.red);
    }
    let count = listed.len() + others.len();
    let mut prefs = prefs;
    prefs.can_set_default |= chat.dir.is_none() && prefs.current.is_some();
    ScrollArea::vertical().id_salt(("model-list", &q, find_id)).max_height(260.0).show_rows(
        ui,
        28.0,
        count,
        |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for i in range {
                if let Some(&m) = listed.get(i) {
                    ui.push_id(m, |ui| model_row(ui, m, m == model, prefs, out, p));
                } else {
                    let (c, m) = others[i - listed.len()];
                    let label = format!("{} · {}", c.name, c.label(m));
                    if menu_row(ui, &label, false, p.ink).on_hover_text(m).clicked() {
                        out.push(Action::Connection(c.id.clone(), m.clone()));
                        find.clear();
                        ui.close();
                    }
                }
            }
        },
    );
    ui.add_space(6.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0, p.hair));
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        let label = if chat.busy() { "Reasoning effort available after this reply" } else { "Reasoning effort" };
        ui.label(RichText::new(label).font(theme::font(11.5)).color(p.faint));
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            ui.add_space(6.0);
            let r = ui.add(
                egui::Label::new(RichText::new("Refresh the list").font(theme::font(11.5)).color(p.faint))
                    .sense(Sense::click()),
            );
            if r.clicked() {
                out.push(Action::RefreshModels);
            }
        });
    });
    ui.add_space(6.0);
    let offered = crate::session::model_efforts(&chat.cfg, None);
    let choices: Vec<(&str, String)> = offered_efforts(effort, &offered)
        .into_iter()
        .map(|e| (e, if e == "high" && offered == ["none", "high"] { "On".into() } else { effort_label(e) }))
        .collect();
    if !choices.is_empty() && !chat.busy() {
        if let Some(level) = segmented(ui, effort, &choices, p) {
            out.push(Action::Effort(level.to_string()));
        }
    }
    ui.add_space(2.0);
    ui.ctx().data_mut(|d| d.insert_temp(find_id, find));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favorites_rank_first_and_still_match_model_search() {
        let favorites = vec!["gpt-6.3-astra".into(), "saved-offline".into()];
        let catalog = vec!["another".into(), "gpt-6.3-astra".into(), "selected".into()];
        let prefs = PickerPreferences {
            favorites: &favorites,
            default: Some("selected"),
            can_set_default: true,
            ..Default::default()
        };
        assert_eq!(
            listed_models(&catalog, "selected", prefs, ""),
            ["gpt-6.3-astra", "saved-offline", "selected", "another"]
        );
        assert_eq!(listed_models(&catalog, "selected", prefs, "gpt-6.3"), ["gpt-6.3-astra"]);
        assert_eq!(listed_models(&catalog, "selected", prefs, "gpt-6.3 astra"), ["gpt-6.3-astra"]);
    }

    #[test]
    fn efforts_are_named_and_offered_as_on_the_python_page() {
        assert_eq!(effort_label("none"), "Off");
        assert!(offered_efforts("high", &[]).is_empty());
        assert_eq!(offered_efforts("high", &["none", "high"]), ["none", "high"]);
        assert_eq!(effort_label("xhigh"), "Extra high");
        assert_eq!(effort_label("medium"), "Medium");
        assert_eq!(
            offered_efforts("high", crate::modelmetadata::DEFAULT_EFFORTS),
            ["low", "medium", "high", "xhigh", "max"]
        );
        // an effort set elsewhere stays in the bar, in its place among the levels
        assert_eq!(
            offered_efforts("none", crate::modelmetadata::DEFAULT_EFFORTS),
            ["none", "low", "medium", "high", "xhigh", "max"]
        );
    }

    #[test]
    fn stable_markdown_prefix_respects_fences_and_matches_full_parse() {
        assert_eq!(stable_markdown_prefix("short\n\nparagraph"), 0);
        let intro = format!("{}\n\n", "Intro paragraph text. ".repeat(60));
        let open_fence = format!("{intro}```rust\nfn main() {{\n\nprintln!(\"hi\");\n");
        let split = stable_markdown_prefix(&open_fence);
        assert_eq!(&open_fence[..split], intro);
        let closed = format!("{intro}```rust\nfn main() {{}}\n```\n\nSecond paragraph.\n\nTail");
        let split2 = stable_markdown_prefix(&closed);
        assert_eq!(&closed[..split2], format!("{intro}```rust\nfn main() {{}}\n```\n\nSecond paragraph.\n\n"));
        let mut inc = md::parse(&closed[..split2]);
        inc.extend(md::parse(&closed[split2..]));
        assert_eq!(inc.len(), md::parse(&closed).len());

        // Equal-length strings sharing head/mid/tail 32-byte slices must never collide in MdCache.
        let mut cache = MdCache::new();
        let pad = "a".repeat(80);
        let s1 = format!("{pad}ALPHA{pad}MID{pad}OMEGA{pad}");
        let s2 = format!("{pad}BETAX{pad}MID{pad}OMEGA{pad}");
        assert_eq!(s1.len(), s2.len());
        let b1 = cache.parsed(Id::unique(("reply", "sess-a", 1usize)), &s1, true);
        let b2 = cache.parsed(Id::unique(("reply", "sess-a", 1usize)), &s2, true);
        assert!(!Arc::ptr_eq(&b1, &b2));
        // Different session/entry identity must not reuse another stream's blocks even with shared prefix.
        let b3 = cache.parsed(Id::unique(("reply", "sess-b", 1usize)), &s1, true);
        assert!(!Arc::ptr_eq(&b1, &b3));

        // A later chunk introducing a link-reference definition must re-parse earlier blocks so references resolve.
        let ref_intro = format!("See [docs][d] here. {}\n\nSecond paragraph.", "word ".repeat(60));
        let stream = Id::unique(("reply", "sess-ref", 0usize));
        let before_def = cache.parsed(stream, &ref_intro, true);
        let with_def = format!("{ref_intro}\n\n[d]: https://example.com\n");
        let after_def = cache.parsed(stream, &with_def, true);
        let full_parsed = md::parse(&with_def);
        assert_eq!(after_def.len(), full_parsed.len());
        assert!(!Arc::ptr_eq(&before_def[0], &after_def[0]));
        if let md::Block::Paragraph(spans) = after_def[0].as_ref() {
            assert!(spans.iter().any(|sp| sp.link.as_deref() == Some("https://example.com")));
        } else {
            panic!("expected paragraph");
        }

        // Quoted link-reference definitions resolve globally in pulldown-cmark too (both late and early).
        let stream_q = Id::unique(("reply", "sess-qref", 0usize));
        let _ = cache.parsed(stream_q, &ref_intro, true);
        let with_quoted_def = format!("{ref_intro}\n\n> [d]: https://quoted.example\n");
        let after_q = cache.parsed(stream_q, &with_quoted_def, true);
        if let md::Block::Paragraph(spans) = after_q[0].as_ref() {
            assert!(spans.iter().any(|sp| sp.link.as_deref() == Some("https://quoted.example")));
        } else {
            panic!("expected paragraph");
        }
        let early_q = format!("> [d]: https://early.example\n\n{}\n\nMid paragraph.", "word ".repeat(60));
        assert_eq!(stable_markdown_prefix(&early_q), 0);
        let stream_early = Id::unique(("reply", "sess-early-q", 0usize));
        let _ = cache.parsed(stream_early, &early_q, true);
        let early_plus_use = format!("{early_q}\n\nUse [docs][d].");
        let resolved_early = cache.parsed(stream_early, &early_plus_use, true);
        if let md::Block::Paragraph(spans) = resolved_early.last().unwrap().as_ref() {
            assert!(spans.iter().any(|sp| sp.link.as_deref() == Some("https://early.example")));
        } else {
            panic!("expected paragraph");
        }

        // Escaped brackets in labels and multiline labels whose closing line begins with `]:` must also invalidate.
        let esc_intro = format!("See [esc][a\\]b] here. {}\n\nSecond paragraph.", "word ".repeat(60));
        let stream_esc = Id::unique(("reply", "sess-esc", 0usize));
        let _ = cache.parsed(stream_esc, &esc_intro, true);
        let with_esc = format!("{esc_intro}\n\n[a\\]b]: https://escaped.example\n");
        let after_esc = cache.parsed(stream_esc, &with_esc, true);
        if let md::Block::Paragraph(spans) = after_esc[0].as_ref() {
            assert!(spans.iter().any(|sp| sp.link.as_deref() == Some("https://escaped.example")));
        } else {
            panic!("expected paragraph");
        }
        let ml_intro = format!("See [multi][m] here. {}\n\nSecond paragraph.", "word ".repeat(60));
        let stream_ml = Id::unique(("reply", "sess-ml", 0usize));
        let _ = cache.parsed(stream_ml, &ml_intro, true);
        let with_ml = format!("{ml_intro}\n\n[m\n]: https://multiline.example\n");
        let after_ml = cache.parsed(stream_ml, &with_ml, true);
        if let md::Block::Paragraph(spans) = after_ml[0].as_ref() {
            assert!(spans.iter().any(|sp| sp.link.as_deref() == Some("https://multiline.example")));
        } else {
            panic!("expected paragraph");
        }
    }
}
