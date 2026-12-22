//! The context meter beside the model chip (`#context`), and the window it opens: how full the model's context is
//! and what fills it, kept current while a turn runs. Looking changes nothing the model reads.
use super::details::{self, KINDS};
use super::theme::{self, Palette};
use super::{hairline, view};
use crate::chat::Chat;
use crate::render::{kfmt, ContextUse};
use crate::web;
use eframe::egui;
use egui::{pos2, vec2, Align, Color32, Id, Rect, RichText, Sense, Shape, Stroke, Ui};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};

/// Where the terminal warns too, and where hardly any room is left.
const HIGH: f64 = 0.85;
const FULL: f64 = 0.95;

type Sums = [f64; KINDS.len()];

/// What the transcript is made of, by kind. Reading it can take a while in a long session, so a thread does, and
/// the last answer stays up until the next one.
#[derive(Default)]
struct Breakdown {
    of: Option<(PathBuf, ContextUse)>,
    pending: Option<Receiver<Sums>>,
    sums: Option<Sums>,
}

impl Breakdown {
    fn update(&mut self, dir: &Path, used: &ContextUse, ctx: &egui::Context) {
        if self.of.as_ref().is_some_and(|(d, _)| d != dir) {
            *self = Self::default();
        }
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(sums) => self.sums = Some(sums),
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {}
            }
            self.pending = None;
        }
        if self.of.as_ref().is_some_and(|(_, u)| u == used) {
            return;
        }
        self.of = Some((dir.to_owned(), used.clone()));
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        let (dir, tokens, ctx) = (dir.to_owned(), used.tokens, ctx.clone());
        std::thread::spawn(move || {
            let mut sums = Sums::default();
            for item in web::saved_context(&dir, tokens)["items"].as_array().into_iter().flatten() {
                sums[details::kind(item)] += item["tokens"].as_f64().unwrap_or(0.);
            }
            if tx.send(sums).is_ok() {
                ctx.request_repaint();
            }
        });
    }

    /// The sums, scaled to what the context holds now.
    fn scaled(&self, tokens: u64) -> Option<Sums> {
        let sums = self.sums?;
        let total = sums.iter().sum::<f64>();
        (total > 0.).then(|| sums.map(|n| n * tokens as f64 / total))
    }
}

fn tone(share: f64, calm: Color32, p: &Palette) -> Color32 {
    if share >= FULL {
        p.red
    } else if share >= HIGH {
        p.amber
    } else {
        calm
    }
}

fn percent(share: f64) -> String {
    format!("{:.0}%", 100. * share)
}

/// "178.2K of 1.0M tokens"
fn amount(used: &ContextUse) -> String {
    match used.window {
        Some(w) => format!("{} of {} tokens", kfmt(used.tokens as f64), kfmt(w as f64)),
        None => format!("{} tokens", kfmt(used.tokens as f64)),
    }
}

/// "in 13.3M (99% cached) · out 82.3K · $5.19"
fn spent(used: &ContextUse) -> String {
    let cached = if used.input > 0 && used.cached > 0 {
        format!(" ({:.0}% cached)", 100. * used.cached as f64 / used.input as f64)
    } else {
        String::new()
    };
    let cost = if used.cost.is_empty() { String::new() } else { format!(" · {}", used.cost) };
    format!("in {}{cached} · out {}{cost}", kfmt(used.input as f64), kfmt(used.output as f64))
}

fn ring(ui: &Ui, rect: Rect, share: f64, p: &Palette) {
    let (center, radius) = (rect.center(), rect.width() / 2. - 1.5);
    ui.painter().circle_stroke(center, radius, Stroke::new(2.5, p.press));
    let steps = (share * 48.).ceil().max(1.) as usize;
    let arc = (0..=steps).map(|i| {
        let angle = std::f64::consts::TAU * share * i as f64 / steps as f64;
        center + radius * vec2(angle.sin() as f32, -angle.cos() as f32)
    });
    ui.painter().add(Shape::line(arc.collect(), Stroke::new(2.5, tone(share, p.soft, p))));
}

/// The ring and the percentage. Nothing before the first request: there is nothing to measure yet.
pub(super) fn meter(ui: &mut Ui, chat: &Chat, actions: &mut Vec<view::Action>, p: &Palette) {
    let used = &chat.context;
    let Some(dir) = chat.dir.as_deref().filter(|_| used.tokens > 0) else { return };
    let share = used.share();
    let label = share.map_or_else(|| kfmt(used.tokens as f64), percent);
    let color = tone(share.unwrap_or(0.), p.muted, p);
    let text = ui.fonts_mut(|f| f.layout_no_wrap(label.clone(), theme::font(12.5), color));
    let mark = if share.is_some() { 19. } else { 0. };
    let (rect, r) = ui.allocate_exact_size(vec2(8. + mark + text.size().x + 8., 26.), Sense::click());
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Context window, {label} used")));
    view::focus_ring(ui, &r, p);
    if r.hovered() {
        ui.painter().rect_filled(rect, 7., p.hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let (left, cy) = (rect.left() + 8., rect.center().y);
    if let Some(share) = share {
        ring(ui, Rect::from_center_size(pos2(left + 7., cy), vec2(14., 14.)), share, p);
    }
    ui.painter().galley(pos2(left + mark, cy - text.size().y / 2.), text, color);
    let r = r.on_hover_text(format!("Context window: {}", amount(used)));
    view::menu(&r, p)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .align(egui::RectAlign::TOP_END)
        .gap(6.)
        .width(300.)
        .show(|ui| {
            let id = Id::unique("context-breakdown");
            let kept = ui.data_mut(|d| d.get_temp_mut_or_default::<Arc<Mutex<Breakdown>>>(id).clone());
            let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
            kept.update(dir, used, ui.ctx());
            window(ui, used, kept.scaled(used.tokens), actions, p);
        });
}

fn window(ui: &mut Ui, used: &ContextUse, sums: Option<Sums>, actions: &mut Vec<view::Action>, p: &Palette) {
    let share = used.share();
    egui::Frame::new().inner_margin(egui::Margin::symmetric(8, 6)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 6.;
        let row = |ui: &mut Ui, dot: Option<Color32>, name: RichText, value: RichText| {
            ui.horizontal(|ui| {
                if let Some(color) = dot {
                    let (rect, _) = ui.allocate_exact_size(vec2(8., 8.), Sense::hover());
                    ui.painter().rect_filled(rect, 2., color);
                }
                ui.label(name);
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| ui.label(value));
            });
        };
        let title = RichText::new("Context window").font(theme::font_semibold(13.5)).color(p.ink);
        let level = share.map(percent).unwrap_or_default();
        let color = tone(share.unwrap_or(0.), p.ink, p);
        row(ui, None, title, RichText::new(level).font(theme::font_semibold(13.5)).color(color));
        ui.label(RichText::new(amount(used)).font(theme::secondary_font()).color(p.secondary));

        // The window's whole width; without a known window, what is in the context fills it.
        let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 8.), Sense::hover());
        let filled = Rect::from_min_size(bar.min, vec2(bar.width() * share.unwrap_or(1.) as f32, bar.height()));
        ui.painter().rect_filled(bar, 3., p.press);
        let hue = |i: usize| {
            let [r, g, b] = KINDS[i].2;
            Color32::from_rgb(r, g, b)
        };
        if let Some(sums) = &sums {
            let mut x = filled.left();
            for (i, n) in sums.iter().enumerate() {
                let w = filled.width() * (n / used.tokens as f64) as f32;
                ui.painter().rect_filled(Rect::from_min_size(pos2(x, bar.top()), vec2(w, bar.height())), 0., hue(i));
                x += w;
            }
        } else {
            ui.painter().rect_filled(filled, 3., p.faint);
        }
        ui.add_space(2.);
        let name = |text: &str| RichText::new(text).font(theme::font(13.)).color(p.soft);
        let value = |n: f64| RichText::new(kfmt(n)).font(theme::font(13.)).color(p.secondary);
        for (i, n) in sums.iter().flatten().enumerate().filter(|(_, n)| **n >= 0.5) {
            row(ui, Some(hue(i)), name(KINDS[i].1), value(*n));
        }
        if let Some(w) = used.window {
            row(ui, Some(p.press), name("Free"), value(w.saturating_sub(used.tokens) as f64));
        } else {
            let note = RichText::new("No window size is set for this conversation.").font(theme::font(12.));
            ui.add(egui::Label::new(note.color(p.secondary)).wrap());
        }
        hairline(ui, p);
        let total = RichText::new(format!("Session {}", spent(used))).font(theme::font(12.)).color(p.secondary);
        ui.add(egui::Label::new(total).wrap());
    });
    let look = "Look inside the model's context";
    let r = view::menu_row(ui, look, false, p.soft);
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::MenuItem, true, look));
    if r.clicked() {
        actions.push(view::Action::Context);
        ui.close();
    }
}
