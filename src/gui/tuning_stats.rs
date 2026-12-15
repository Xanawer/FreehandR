//! Cache the snapshot while Settings is open; never query SQLite on every paint.
use super::{body, button, theme, view, Palette, RichText, Ui};
use crate::runtime::telemetry;
use eframe::egui;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

type Proof = Result<telemetry::proof::Audit, &'static str>;

#[derive(Default)]
pub(super) struct Panel {
    period: Option<i32>,
    session: Option<PathBuf>,
    checking: Option<Receiver<Proof>>,
    proof: Option<Proof>,
    index: usize,
    notice: Option<&'static str>,
    snapshot: Option<Result<Value, &'static str>>,
}

impl Panel {
    pub fn invalidate(&mut self) {
        self.snapshot = None;
        self.proof = None;
        self.checking = None;
        self.index = 0;
        self.notice = None;
    }

    pub fn show(&mut self, ui: &mut Ui, dir: Option<&Path>, p: &Palette) {
        if self.session.as_deref() != dir {
            self.invalidate();
            self.session = dir.map(Path::to_owned);
            if dir.is_none() {
                self.period = None;
            }
        }
        ui.add_space(8.);
        ui.horizontal_wrapped(|ui| {
            for (days, name) in [(1, "Today"), (7, "7 days"), (30, "30 days"), (0, "This chat · 30 days")] {
                if days == 0 && dir.is_none() {
                    continue;
                }
                if ui.selectable_label(self.period.unwrap_or(7) == days, name).clicked() {
                    self.period = Some(days);
                    self.invalidate();
                }
            }
            if view::icon_button(ui, "refresh", 16., 26., p.muted, "Refresh savings").clicked() {
                self.invalidate();
            }
        });
        let days = self.period.unwrap_or(7);
        let result = self.snapshot.get_or_insert_with(|| {
            if days == 0 {
                telemetry::report(30, dir)
            } else {
                telemetry::report(days, None)
            }
        });
        let report = match result {
            Ok(data) => data,
            Err(error) => return body(ui, error, p),
        };
        if report["telemetry"] != true {
            body(ui, "Recording off. Only earlier activity is shown.", p);
        }
        for (key, title, unit) in [("rtk", "RTK", "body tokens"), ("pxpipe", "PXPipe", "receipt tokens")] {
            let s = &report[key];
            let status = s["health"].as_str().unwrap_or_default();
            let fig = format!(
                "{title} · {status}     {} → {} {unit} · {} saved",
                s["tokens_before"], s["tokens_after"], s["tokens_saved"]
            );
            ui.add_space(6.);
            ui.label(RichText::new(fig).font(theme::font_medium(13.)).color(p.ink));
            if s["legacy_estimate"]["edits"] != 0 {
                let n = &s["legacy_estimate"]["tokens_saved"];
                body(ui, &format!("Earlier estimate: {n} tokens saved (excluded)."), p);
            }
            if s["eligible"] == 0 && s["skipped"] == 0 {
                continue;
            }
            let last = s["last_success"]
                .as_i64()
                .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
                .map(|t| t.with_timezone(&chrono::Local).format("%b %d, %H:%M").to_string())
                .unwrap_or_else(|| "—".into());
            let avg = s["avg_ms"].as_f64().map(|n| format!("{n:.2} ms")).unwrap_or_else(|| "—".into());
            body(
                ui,
                &format!(
                    "{} / {} eligible compressed · {} skipped · {} failed · {} timeouts",
                    s["compressed"], s["eligible"], s["skipped"], s["failed"], s["timeouts"]
                ),
                p,
            );
            body(ui, &format!("Last compression: {last} · Mean: {avg} · {} edits", s["edits"]), p);
            if let Some(reasons) = s["reasons"].as_object().filter(|v| !v.is_empty()) {
                let details = reasons
                    .iter()
                    .map(|(k, v)| format!("{}: {v}", k.replace('_', " ")))
                    .collect::<Vec<_>>()
                    .join(" · ");
                body(ui, &details, p);
            }
        }
        ui.add_space(6.);
        body(
            ui,
            "Measured locally with o200k_base. RTK counts results once; PXPipe counts timing lines, including \
             repeats. Neither figure represents billed usage.",
            p,
        );
        if let Some(dir) = dir {
            self.audit(ui, dir, p);
        } else {
            body(ui, "Open a chat to verify its savings.", p);
        }
    }

    fn start(&mut self, ui: &Ui, dir: &Path, preview: bool) {
        self.invalidate();
        self.period = Some(0);
        let (tx, rx) = mpsc::channel();
        self.checking = Some(rx);
        let ctx = ui.ctx().clone();
        let dir = dir.to_owned();
        std::thread::spawn(move || {
            let _ = tx.send(telemetry::proof::verify(&dir, 30, preview));
            ctx.request_repaint();
        });
    }

    fn audit(&mut self, ui: &mut Ui, dir: &Path, p: &Palette) {
        ui.add_space(6.);
        if let Some(rx) = &self.checking {
            self.proof = Some(match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return body(ui, "Checking local logs…", p),
                Err(_) => Err("Could not finish the local check."),
            });
            self.checking = None;
        }
        if button(ui, "Verify this chat", false, p) {
            return self.start(ui, dir, false);
        }
        let Some(result) = &mut self.proof else { return };
        let audit = match result {
            Ok(a) => a,
            Err(e) => return body(ui, e, p),
        };
        let report = &audit.report;
        let status = match report["status"].as_str() {
            Some("verified") => "Verified against local logs and trace · 30 days",
            Some("partial") => "Older estimates excluded.",
            Some("unavailable") => return body(ui, "Older activity has no proof references.", p),
            Some("empty") => return body(ui, "No recorded reductions in this chat.", p),
            _ => "Counts differ from the recount.",
        };
        body(ui, status, p);
        for (title, key) in [("RTK", "rtk"), ("PXPipe", "pxpipe")] {
            let saved = &report[key]["recorded"]["tokens_saved"];
            let counted = &report[key]["recounted"]["tokens_saved"];
            body(ui, &format!("{title}: {saved} recorded / {counted} recounted"), p);
        }
        let private = !audit.previews.is_empty();
        let mut reveal = false;
        ui.horizontal(|ui| {
            reveal = button(ui, if private { "Hide proof" } else { "View proof" }, false, p);
            if button(ui, "Export counts", false, p) {
                if let Some(path) = rfd::FileDialog::new().set_file_name("freehandr-proof.json").save_file() {
                    self.notice = Some(audit.export(&path).err().unwrap_or("Saved counts only."));
                }
            }
        });
        if let Some(msg) = self.notice {
            body(ui, msg, p);
        }
        if reveal {
            if !private {
                return self.start(ui, dir, true);
            }
            audit.previews.clear();
            self.index = 0;
            return;
        }
        if !private {
            return body(ui, "View proof reveals private tool output. Exports contain counts only.", p);
        }
        let len = audit.previews.len();
        ui.horizontal(|ui| {
            if ui.add_enabled(self.index > 0, egui::Button::new("Previous")).clicked() {
                self.index -= 1;
            }
            ui.label(format!("{} / {len}", self.index + 1));
            if ui.add_enabled(self.index + 1 < len, egui::Button::new("Next")).clicked() {
                self.index += 1;
            }
        });
        let row = &report["rows"][self.index];
        let helper = if row["helper"] == "rtk" { "RTK" } else { "PXPipe" };
        let title = format!(
            "{helper} · Request {} · {} → {} tokens",
            row["request"], row["tokens_before"], row["tokens_after"]
        );
        body(ui, &title, p);
        let pair = &audit.previews[self.index];
        ui.columns(2, |columns| {
            for (i, key) in ["before", "after"].into_iter().enumerate() {
                columns[i].label(if i == 0 { "Before" } else { "After" });
                egui::ScrollArea::vertical().id_salt((key, self.index)).max_height(130.).show(&mut columns[i], |ui| {
                    let text = RichText::new(pair[key].as_str().unwrap_or_default()).monospace();
                    ui.add(egui::Label::new(text).wrap().selectable(true));
                });
            }
        });
        if let Some(n) = row["provider_input_tokens"].as_u64() {
            body(ui, &format!("Provider-reported input: {n} tokens for the whole request, not savings."), p);
        }
        body(ui, "Excerpts from the first 20 batches. One timing line per PXPipe batch. Counts use full text.", p);
    }
}
