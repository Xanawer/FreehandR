//! The session's changes and current model context. Only a matching session, tab and checkpoint can
//! consume a background result. Selecting history compares the two recorded commits, never today's files.
mod patch;
mod review;
use super::*;
use crate::render::kfmt;
use crate::snapshots::Snapshots;
use crate::util::s;
use crate::web;
use review::Review;
use serde_json::Value;
use std::sync::mpsc::{self, Receiver, TryRecvError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Tab {
    #[default]
    Changes,
    Context,
}

#[derive(Clone, PartialEq, Eq)]
struct Query {
    dir: PathBuf,
    work: PathBuf,
    tab: Tab,
    commit: Option<String>,
    file: Option<String>,
    /// For the context: the tokens it holds, which move with every request of a running turn.
    used: u64,
}

#[derive(Default)]
struct Data {
    entries: Vec<Value>,
    details: Value,
    patch: patch::Patch,
    cut: bool,
}

fn changes(snaps: &Snapshots, commit: Option<&str>, file: Option<&str>) -> Result<Data, String> {
    if let Some(off) = snaps.disabled() {
        return Err(off);
    }
    let entries = snaps.entries();
    let (entry, end) = if let Some(id) = commit {
        let entry = entries.iter().find(|e| e["commit"] == id).ok_or("That checkpoint is no longer available.")?;
        let end = entry["end"].as_str().ok_or("This turn has no saved end checkpoint.")?;
        (entry, Some(end))
    } else {
        let Some(last) = entries.last() else { return Ok(Data::default()) };
        (last, None)
    };
    let id = s(entry, "commit");
    let mut diff = snaps.diff(id, end, if file.is_none() { 400_000 } else { 0 }, &[]).map_err(|e| e.to_string())?;
    diff["label"] = entry["label"].clone();
    let (patch, cut) = if let Some(file) = file {
        let list = diff["files"].as_array().map(Vec::as_slice).unwrap_or_default();
        if !list.iter().any(|f| f["path"] == file) {
            return Err("This file is no longer in the diff. Choose all files to refresh.".into());
        }
        let one = snaps.diff(id, diff["to"].as_str(), 400_000, &[file.to_owned()]).map_err(|e| e.to_string())?;
        (s(&one, "patch").to_string(), one["cut"] == true)
    } else {
        let patch = diff["patch"].take();
        (patch.as_str().unwrap_or_default().to_string(), diff["cut"] == true)
    };
    Ok(Data { entries, details: diff, patch: patch.into(), cut })
}

fn changes_for_file(
    snaps: &Snapshots,
    entries: Vec<Value>,
    details: Value,
    file: Option<&str>,
) -> Result<Data, String> {
    let id = s(&details, "commit").to_owned();
    let to = details["to"].as_str().map(str::to_owned);
    if let Some(file) = file {
        let list = details["files"].as_array().map(Vec::as_slice).unwrap_or_default();
        if !list.iter().any(|f| f["path"] == file) {
            return Err("This file is no longer in the diff. Choose all files to refresh.".into());
        }
        let one = snaps.diff(&id, to.as_deref(), 400_000, &[file.to_owned()]).map_err(|e| e.to_string())?;
        return Ok(Data { entries, details, patch: s(&one, "patch").to_string().into(), cut: one["cut"] == true });
    }
    let one = snaps.diff(&id, to.as_deref(), 400_000, &[]).map_err(|e| e.to_string())?;
    Ok(Data { entries, details, patch: s(&one, "patch").to_string().into(), cut: one["cut"] == true })
}

impl Query {
    fn read(&self, cached: Option<(Vec<Value>, Value)>) -> Result<Data, String> {
        match self.tab {
            Tab::Changes => {
                let snaps = Snapshots::new(&self.dir, &self.work);
                if let Some((entries, details)) = cached {
                    return changes_for_file(&snaps, entries, details, self.file.as_deref());
                }
                changes(&snaps, self.commit.as_deref(), self.file.as_deref())
            }
            Tab::Context => Ok(Data { details: web::saved_context(&self.dir, self.used), ..Default::default() }),
        }
    }
}

#[derive(Default)]
pub(super) struct Drawer {
    pub(super) open: bool,
    tab: Tab,
    commit: Option<String>,
    file: Option<String>,
    last: Option<Query>,
    pending: Option<Receiver<Result<Data, String>>>,
    data: Option<Result<Data, String>>,
    busy: bool,
    wrap: bool,
    reload: bool,
    review: Option<Review>,
    in_modal: bool,
}

impl Drawer {
    pub(super) fn toggle(&mut self) {
        self.open = !self.open;
        self.reload = self.open;
    }

    pub(super) fn select(&mut self, tab: Tab) {
        self.open = true;
        self.tab = tab;
        self.reload = true;
    }

    pub(super) fn reset(&mut self) {
        self.commit = None;
        self.file = None;
        self.reload = true;
    }

    fn update(&mut self, chat: &Chat, wake: Notify) {
        let Some(dir) = &chat.dir else {
            self.open = false;
            return;
        };
        let work = chat.workdir();
        if self.last.as_ref().is_some_and(|q| q.dir != *dir || q.work != work) {
            self.reset();
        }
        if self.busy != chat.busy() {
            self.busy = chat.busy();
            if self.tab == Tab::Context || self.commit.is_none() {
                self.reload = true;
            }
        }
        let used = if self.tab == Tab::Context { chat.context.tokens } else { 0 };
        let unchanged = !self.reload
            && self.last.as_ref().is_some_and(|q| {
                q.dir == *dir
                    && q.work == work
                    && q.tab == self.tab
                    && q.commit == self.commit
                    && q.file == self.file
                    && q.used == used
            });
        if !unchanged {
            // Only reuse a captured diff endpoint for immutable historical checkpoints, not live working-tree diffs.
            let cached = (!self.reload
                && self.tab == Tab::Changes
                && self.commit.is_some()
                && self.last.as_ref().is_some_and(|q| {
                    q.dir == *dir && q.work == work && q.tab == Tab::Changes && q.commit == self.commit
                }))
            .then(|| self.data.as_ref().and_then(|r| r.as_ref().ok()))
            .flatten()
            .filter(|d| !d.details["commit"].as_str().unwrap_or("").is_empty() && d.details["to"].is_string())
            .map(|d| (d.entries.clone(), d.details.clone()));
            let query = Query {
                dir: dir.clone(),
                work: work.to_owned(),
                tab: self.tab,
                commit: self.commit.clone(),
                file: self.file.clone(),
                used,
            };
            self.reload = false;
            // The context is followed as a turn runs: what is shown stays, and stays scrolled, until the new one.
            if used == 0 || self.last.as_ref().is_none_or(|q| q.dir != query.dir || q.tab != query.tab) {
                self.data = None;
            }
            self.review = None;
            self.last = Some(query.clone());
            let (tx, rx) = mpsc::channel();
            self.pending = Some(rx);
            std::thread::spawn(move || {
                if tx.send(query.read(cached)).is_ok() {
                    wake();
                }
            });
        }
        let Some(rx) = &self.pending else { return };
        match rx.try_recv() {
            Ok(data) => self.data = Some(data),
            Err(TryRecvError::Disconnected) => self.data = Some(Err("Unable to load details.".into())),
            Err(TryRecvError::Empty) => return,
        }
        self.pending = None;
    }

    pub(super) fn overlay(&self, width: f32) -> bool {
        self.open && width < 825.
    }

    pub(super) fn show(&mut self, ui: &mut Ui, open: &mut Open, wake: Notify, p: &Palette) {
        let chat = &open.chat;
        if !self.open || chat.dir.is_none() {
            self.open = false;
            return;
        }
        self.update(chat, wake);
        let width = ui.available_width();
        let frame = Frame::new().fill(p.side).inner_margin(Margin::same(14));
        self.in_modal = self.overlay(width);
        if self.in_modal {
            let r =
                egui::Modal::new(Id::unique("session-details")).frame(frame.corner_radius(12)).show(ui.ctx(), |ui| {
                    ui.set_width((ui.ctx().content_rect().width() - 88.).min(650.));
                    ui.set_height(ui.ctx().content_rect().height() - 108.);
                    self.body(ui, open, p);
                });
            if r.should_close() {
                self.open = false;
            }
        } else {
            egui::Panel::right("session-details")
                .resizable(true)
                .frame(frame)
                .default_size(390.)
                .size_range(326.0..=(width - 470.).min(900.))
                .show(ui, |ui| self.body(ui, open, p));
        }
    }

    fn body(&mut self, ui: &mut Ui, open: &mut Open, p: &Palette) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Changes, "Changes");
            ui.selectable_value(&mut self.tab, Tab::Context, "Context");
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if view::icon_button(ui, "close", 16., 26., p.muted, "Close details").clicked() {
                    self.open = false;
                }
                if view::icon_button(ui, "refresh", 16., 26., p.muted, "Refresh").clicked() {
                    self.reload = true;
                }
            });
        });
        hairline(ui, p);
        if self.last.as_ref().is_some_and(|q| q.tab != self.tab) {
            ui.ctx().request_repaint();
            return;
        }
        if self.review.is_some() {
            self.review(ui, open, p);
            return;
        }
        match self.data.as_ref() {
            None => {
                ui.spinner();
            }
            Some(Err(msg)) => {
                body(ui, msg, p);
                if button(ui, "Show latest", false, p) {
                    self.reset();
                }
            }
            Some(Ok(data)) if self.tab == Tab::Context => context(ui, &data.details, p),
            Some(Ok(data)) => {
                if data.details["files"].as_array().is_some_and(|list| !list.is_empty()) {
                    ui.horizontal_wrapped(|ui| {
                        if !self.busy && self.commit.is_none() {
                            let label = if self.file.is_some() { "Revert this file…" } else { "Undo changes…" };
                            if button(ui, label, false, p) {
                                if let Some(q) = &self.last {
                                    self.review = Some(Review::start(q, &data.details, ui.ctx()));
                                }
                            }
                        }
                        if let Some(path) = &self.file {
                            if button(ui, "Feedback…", false, p) {
                                self.review = Some(Review::Feedback { path: path.clone(), text: String::new() });
                            }
                        }
                    });
                }
                let options = Choices { commit: &mut self.commit, file: &mut self.file, wrap: &mut self.wrap };
                patch(ui, data, options, p);
            }
        }
        if self.reload || self.last.as_ref().is_some_and(|q| q.commit != self.commit || q.file != self.file) {
            ui.ctx().request_repaint();
        }
    }
}

struct Choices<'a> {
    commit: &'a mut Option<String>,
    file: &'a mut Option<String>,
    wrap: &'a mut bool,
}

fn patch(ui: &mut Ui, data: &Data, choices: Choices<'_>, p: &Palette) {
    let v = &data.details;
    let files = v["files"].as_array().map(Vec::as_slice).unwrap_or_default();
    if data.entries.is_empty() {
        body(ui, "No saved checkpoint yet. Changes will appear after a message in a tracked folder.", p);
        return;
    }
    let historical = choices.commit.is_some();
    let label = s(v, "label");
    let name = if historical {
        format!("In “{label}”")
    } else if label.is_empty() {
        "Since your last message".into()
    } else {
        format!("Since “{label}”")
    };
    let select = ui.add(
        egui::Button::new(RichText::new(name).font(theme::font_medium(13.)))
            .truncate()
            .right_text("⌄")
            .min_size(egui::vec2(ui.available_width(), 28.)),
    );
    view::menu(&select, p).width(290.).show(|ui| {
        if view::menu_row(ui, "Since your last message", !historical, p.ink).clicked() {
            *choices.commit = None;
            *choices.file = None;
            ui.close();
        }
        ScrollArea::vertical().max_height(260.).show(ui, |ui| {
            for (idx, row) in data.entries.iter().enumerate().rev().filter(|(_, e)| e["end"].is_string()) {
                let label = format!("{}. {}", idx + 1, s(row, "label"));
                let id = s(row, "commit");
                if view::menu_row(ui, &label, choices.commit.as_deref() == Some(id), p.ink).clicked() {
                    *choices.commit = Some(id.to_owned());
                    *choices.file = None;
                    ui.close();
                }
            }
        });
    });
    if files.is_empty() {
        body(
            ui,
            if historical { "No files changed in this turn." } else { "No files have changed since this message." },
            p,
        );
        return;
    }
    let total = |key: &str| files.iter().filter_map(|f| f[key].as_u64()).sum::<u64>();
    ui.horizontal_wrapped(|ui| {
        if ui.selectable_label(choices.file.is_none(), format!("All files ({})", files.len())).clicked() {
            *choices.file = None;
        }
        ui.colored_label(p.ok, format!("+{}", total("added")));
        ui.colored_label(p.red, format!("−{}", total("deleted")));
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if view::icon_button(ui, "copy", 15., 24., p.muted, "Copy the displayed patch").clicked() {
                ui.ctx().copy_text(data.patch.text.clone());
            }
            let ink = if *choices.wrap { p.violet } else { p.muted };
            if view::icon_button(ui, "wrap", 15., 24., ink, "Wrap lines").clicked() {
                *choices.wrap = !*choices.wrap;
            }
        });
    });
    let row_height = ui
        .spacing()
        .interact_size
        .y
        .max(ui.fonts_mut(|f| f.row_height(&theme::mono(12.))) + 2. * ui.spacing().button_padding.y);
    ScrollArea::vertical()
        .id_salt(("changed-files", &v["commit"].as_str()))
        .max_height((ui.available_height() * 0.32).max(48.))
        .auto_shrink([false, true])
        .show_rows(ui, row_height, files.len(), |ui, visible| {
            for f in &files[visible] {
                let name = s(f, "path");
                let delta =
                    if f["binary"] == true { "binary".into() } else { format!("+{} −{}", f["added"], f["deleted"]) };
                let label = format!("{}  {delta}  {name}", s(f, "status"));
                let on = choices.file.as_deref() == Some(name);
                let r = ui.add(
                    egui::Button::selectable(on, RichText::new(label).font(theme::mono(12.)))
                        .min_size(egui::vec2(0., row_height))
                        .truncate(),
                );
                if r.on_hover_text(name).clicked() {
                    *choices.file = (!on).then(|| name.into());
                }
            }
        });
    hairline(ui, p);
    if data.cut {
        ui.colored_label(p.amber, "Patch truncated. Select a file for more detail.");
    }
    let key = ("changes", &v["commit"].as_str(), choices.file.as_ref());
    ScrollArea::new([!*choices.wrap, true])
        .id_salt(key)
        .auto_shrink([false, false])
        .show_viewport(ui, |ui, viewport| data.patch.show(ui, viewport, *choices.wrap, p));
}

pub(super) const KINDS: [(&str, &str, [u8; 3]); 6] = [
    ("user", "You", [58, 120, 255]),
    ("assistant", "The model", [122, 77, 255]),
    ("reasoning", "Thinking", [212, 61, 208]),
    ("call", "Commands", [255, 77, 141]),
    ("result", "Output", [255, 138, 42]),
    ("note", "Notes", [154, 160, 168]),
];

pub(super) fn kind(item: &Value) -> usize {
    KINDS.iter().position(|(key, _, _)| item["kind"] == *key).unwrap_or(KINDS.len() - 1)
}

fn context(ui: &mut Ui, data: &Value, p: &Palette) {
    let items = data["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let tokens = |item: &Value| item["tokens"].as_f64().unwrap_or(0.);
    let total = items.iter().map(tokens).sum::<f64>();
    let used = if tokens(data) > 0. { tokens(data) } else { total };
    let window = data["window"].as_f64().filter(|n| *n > 0.).map(|n| format!(" of {}", kfmt(n))).unwrap_or_default();
    let summary = format!("{} items · about {} tokens{}", items.len(), kfmt(used), window);
    ui.horizontal(|ui| {
        ui.label(RichText::new(summary).font(theme::font_medium(13.)).color(p.ink));
        if view::icon_button(ui, "copy", 14., 22., p.muted, "Copy transcript path").clicked() {
            ui.ctx().copy_text(s(data, "path").into());
        }
    });
    body(ui, "The model reads and edits this transcript. This view is read-only.", p);
    if items.is_empty() {
        return;
    }
    let mut sums = [0.; 6];
    let color = |i: usize| {
        let [r, g, b] = KINDS[i].2;
        Color32::from_rgb(r, g, b)
    };
    ui.add_space(4.);
    let (bar, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 10.), Sense::hover());
    let mut x = bar.left();
    let scale = bar.width() / items.iter().map(|i| tokens(i).max(1.) as f32).sum::<f32>().max(1.);
    for item in items {
        let key = kind(item);
        sums[key] += tokens(item);
        let w = scale * tokens(item).max(1.) as f32;
        let block = Rect::from_min_size(egui::pos2(x, bar.top()), egui::vec2(w, bar.height()));
        ui.painter().rect_filled(block, 0., color(key));
        x += w;
    }
    ui.horizontal_wrapped(|ui| {
        for (i, sum) in sums.iter().enumerate().filter(|(_, n)| **n > 0.) {
            let label = format!("{} {}", KINDS[i].1, kfmt(*sum));
            ui.label(RichText::new(label).font(theme::font_medium(12.)).color(color(i)));
        }
    });
    hairline(ui, p);
    ScrollArea::vertical().auto_shrink([false, false]).id_salt(("items", s(data, "path"))).show_viewport(
        ui,
        |ui, viewport| {
            let draw_item = |ui: &mut Ui, idx: usize, item: &Value| {
                let key = kind(item);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{}  {}", idx + 1, KINDS[key].1)).color(color(key)));
                    ui.label(RichText::new(kfmt(tokens(item))).font(theme::mono(12.)).color(p.muted));
                    if let Some(n) = item["images"].as_u64().filter(|n| *n > 0) {
                        ui.label(RichText::new(format!("Images · {n}")).size(12.).color(p.faint));
                    }
                });
                let preview = s(item, "preview");
                if !preview.is_empty() {
                    ui.add(
                        egui::Label::new(RichText::new(preview).font(theme::font(12.5)).color(p.soft))
                            .wrap()
                            .selectable(true),
                    );
                }
                ui.add_space(8.);
            };
            if items.len() <= 30 {
                for (idx, item) in items.iter().enumerate() {
                    draw_item(ui, idx, item);
                }
                return;
            }
            let est = 56.0f32;
            let first = ((viewport.min.y - 240.0).max(0.0) / est) as usize;
            let first = first.min(items.len());
            if first > 0 {
                ui.add_space(first as f32 * est);
            }
            let mut y = first as f32 * est;
            let mut end = first;
            while end < items.len() && y <= viewport.max.y + 240.0 {
                let before = ui.cursor().top();
                draw_item(ui, end, &items[end]);
                y += (ui.cursor().top() - before).max(est);
                end += 1;
            }
            if end < items.len() {
                ui.add_space((items.len() - end) as f32 * est);
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_long_file_list_only_typesets_visible_filenames() {
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        egui_extras::install_image_loaders(&ctx);
        let files = (0..1000)
            .map(|i| json!({"path":format!("file_{i}"),"added":1,"deleted":0,"status":"A"}))
            .collect::<Vec<_>>();
        let data = Data {
            entries: vec![json!({"commit":"abc"})],
            details: json!({"commit":"abc","files":files}),
            ..Default::default()
        };
        let mut out = ctx.run_ui(Default::default(), |ui| {
            ui.set_width(360.);
            ui.set_height(440.);
            let choices = Choices { commit: &mut None, file: &mut None, wrap: &mut false };
            patch(ui, &data, choices, &theme::palette(true));
            let count = ui.fonts(|f| f.num_galleys_in_cache());
            assert!(count < 100, "laid out {count} strings to list files");
        });
        out.textures_delta.clear();
    }

    #[test]
    fn a_large_patch_only_typesets_the_rows_in_view() {
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        egui_extras::install_image_loaders(&ctx);
        let mut patch_text = String::from("diff --git a/x b/x\n@@ -1,1 +1,10000 @@\n-before\n");
        for n in 0..10_000 {
            patch_text.push_str(&format!("+changed line {n}\n"));
        }
        let data = Data {
            entries: vec![json!({"commit":"abc"})],
            details: json!({"commit":"abc","files":[{"path":"x","added":10000,"deleted":1,"status":"M"}]}),
            patch: patch_text.into(),
            ..Default::default()
        };
        for mut wrap in [false, true] {
            let mut out = ctx.run_ui(Default::default(), |ui| {
                ui.set_width(360.);
                ui.set_height(440.);
                let choices = Choices { commit: &mut None, file: &mut None, wrap: &mut wrap };
                patch(ui, &data, choices, &theme::palette(true));
                let count = ui.fonts(|f| f.num_galleys_in_cache());
                assert!(count < 250, "laid out {count} separate strings with wrap={wrap}");
                assert!(ui.min_rect().width() <= 361.);
            });
            out.textures_delta.clear();
        }
    }

    #[test]
    fn changing_the_view_keeps_later_files_out_of_checkpoint_diffs() {
        let root = tempfile::tempdir().unwrap();
        let (home, dir, work) =
            (root.path().join("home"), root.path().join("home/sessions/s"), root.path().join("work"));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&work).unwrap();
        let snaps = Snapshots::at(&home, &dir, &work);
        let file = work.join("story.txt");
        fs::write(&file, "start\n").unwrap();
        let before = snaps.checkpoint("turn 1").unwrap();
        fs::write(&file, "original\n").unwrap();
        fs::write(work.join("a b"), "second\n").unwrap();
        let end = snaps.finish(&before).unwrap();
        fs::write(&file, "later\n").unwrap();
        let latest = changes(&snaps, None, None).unwrap();
        assert!(latest.patch.text.contains("+later"));
        let then = changes(&snaps, Some(&before), Some("story.txt")).unwrap();
        assert_eq!(then.details["to"], end);
        assert_eq!(then.details["files"].as_array().unwrap().len(), 2);
        assert!(then.patch.text.contains("+original"));
        assert!(!then.patch.text.contains("later") && !then.patch.text.contains("second"));
        assert!(changes(&snaps, Some("missing"), None).is_err());
        assert!(changes(&snaps, Some(&before), Some("../outside")).is_err());
        let next = snaps.checkpoint("turn 2").unwrap();
        assert!(changes(&snaps, Some(&next), None).is_err());
        assert_eq!(fs::read_to_string(file).unwrap(), "later\n");
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        egui_extras::install_image_loaders(&ctx);
        for width in [298., 620.] {
            let mut commit = Some(before.clone());
            let mut file = None;
            let mut wrap = width < 400.;
            let mut out = ctx.run_ui(Default::default(), |ui| {
                ui.set_width(width);
                ui.set_height(400.);
                let choices = Choices { commit: &mut commit, file: &mut file, wrap: &mut wrap };
                patch(ui, &then, choices, &theme::palette(true));
                assert!(ui.min_rect().width() <= width + 1.);
            });
            out.textures_delta.clear();
        }
    }

    #[test]
    fn context_shows_only_safe_previews_and_estimates_both_transcript_shapes() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".state")).unwrap();
        let save = |name: &str, v: Value| util::write_json(&dir.path().join(name), &v).unwrap();
        save("config.json", json!({"context_window":64000}));
        let items = json!([
            {"role":"user","content":[{"type":"input_text","text":"the question"},
                {"type":"input_image","image_url":"omitted"}]},
            {"type":"reasoning","encrypted_content":"private","summary":[]},
            {"type":"function_call","arguments":"{\"command\":\"ls\"}"},
            {"type":"function_call_output","output":"two files"},
            {"role":"assistant","content":"answer"},
            {"role":"user","content":"[harness] turn 1"}
        ]);
        let work: PathBuf = dir.path().into();
        let q = Query { dir: work.clone(), work, tab: Tab::Context, commit: None, file: None, used: 2048 };
        save("transcript.json", items.clone());
        let first = q.read(None).unwrap().details;
        save("transcript.json", json!({"items":items}));
        assert_eq!(q.read(None).unwrap().details, first);
        assert_eq!(first["tokens"], 2048);
        assert_eq!(first["window"], 64000);
        assert_eq!(first["items"][0]["images"], 1);
        assert!(!first.to_string().contains("omitted"));
        assert!(!first["items"].to_string().contains("private"));
        let rows = first["items"].as_array().unwrap();
        let tokens = rows.iter().map(|v| v["tokens"].as_i64().unwrap()).sum::<i64>();
        assert!((tokens - 2048).abs() <= 3);
        assert_eq!(rows.iter().map(kind).collect::<Vec<_>>(), [0, 2, 3, 4, 1, 5]);
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        egui_extras::install_image_loaders(&ctx);
        for width in [298., 640.] {
            let mut out = ctx.run_ui(Default::default(), |ui| {
                ui.set_width(width);
                ui.set_height(350.);
                context(ui, &first, &theme::palette(false));
                assert!(ui.min_rect().width() <= width + 1.);
            });
            out.textures_delta.clear();
        }
    }

    #[test]
    fn drawer_switching_sessions_discards_the_previous_turn_and_background_result() {
        let tmp = tempfile::tempdir().unwrap();
        let mut chat = Chat::new_in(tmp.path(), true);
        let mut drawer = Drawer::default();
        drawer.select(Tab::Context);
        assert!(drawer.overlay(760.));
        assert!(!drawer.overlay(990.));
        let (tx, rx) = mpsc::channel();
        let wake: Notify = Arc::new(move || {
            let _ = tx.send(());
        });
        for id in ["a", "b"] {
            let d = tmp.path().join(id);
            fs::create_dir(&d).unwrap();
            util::write_json(&d.join("transcript.json"), &json!([{"role":"user","content":id}])).unwrap();
            chat.dir = Some(d);
            drawer.update(&chat, wake.clone());
            drawer.commit = Some("old".into());
            drawer.file = Some("old.txt".into());
        }
        drawer.file = None;
        drawer.commit = None;
        while drawer.pending.is_some() {
            rx.recv_timeout(Duration::from_secs(3)).unwrap();
            drawer.update(&chat, wake.clone());
        }
        let data = drawer.data.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(data.details["items"][0]["preview"], "b");
    }
}
