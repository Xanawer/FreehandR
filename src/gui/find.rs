//! The command palette. Title matches appear while typing. A newer query drops the old channel, so a slow
//! journal read cannot replace the results for a different query.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Instant;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Target {
    Open(PathBuf),
    Project(PathBuf),
    New,
    Filter,
    Settings,
    Workbench,
    Activity,
    Changes,
    Context,
    Add,
    ScanRepos,
    Archived,
}

#[derive(Clone)]
struct Hit {
    target: Target,
    label: String,
    detail: String,
    line: String,
}

impl Hit {
    fn group(&self) -> &'static str {
        match self.target {
            Target::Open(_) => "Sessions",
            Target::Project(_) => "Projects",
            _ => "Actions",
        }
    }

    fn session(i: &Info, line: String) -> Self {
        let mut detail = store::session_project(i);
        if i.data.get("archived") == Some(&json!(true)) {
            detail.push_str(" · Archived");
        }
        Self {
            target: Target::Open(i.path.clone()),
            label: if i.title.is_empty() { "(no title)".into() } else { i.title.clone() },
            detail,
            line,
        }
    }

    fn draw(&self, ui: &mut Ui, p: &Palette, selected: bool) -> egui::Response {
        let height = if self.line.is_empty() { 34. } else { 54. };
        let (rect, r) = ui.allocate_exact_size(egui::vec2(ui.available_width(), height), Sense::click());
        if selected || r.hovered() {
            ui.painter().rect_filled(rect, 7., if selected { p.press } else { p.hover });
        }
        let draw = |label: &str, point, width, font, color| {
            let galley = ui.fonts_mut(|f| f.layout_job(view::line(label, font, color, width)));
            ui.painter().galley(point, galley, color);
        };
        let top = rect.min + egui::vec2(10., 8.);
        let width = rect.width() - 20.;
        let left = width * 0.61;
        draw(&self.label, top, left - 14., theme::font_medium(13.5), p.ink);
        draw(&self.detail, top + egui::vec2(left, 1.), width - left, theme::font(12.), p.muted);
        if !self.line.is_empty() {
            draw(&self.line, top + egui::vec2(0., 20.), width, theme::font(12.5), p.soft);
        }
        r.on_hover_cursor(egui::CursorIcon::PointingHand)
    }
}

struct Scan {
    cancel: Arc<AtomicBool>,
    rx: Receiver<Vec<Hit>>,
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(super) struct Search {
    input: String,
    archived: bool,
    needle: Option<String>,
    selected: usize,
    due: Option<Instant>,
    pending: Option<Scan>,
    results: Vec<Hit>,
    projects: Option<Vec<store::Project>>,
}

impl Search {
    fn start(&mut self, infos: &[Info], needle: String, notify: Notify) {
        let sessions = infos.to_vec();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.pending = Some(Scan { cancel: cancel.clone(), rx });
        let names = store::Settings::load().projects.names;
        std::thread::spawn(move || {
            let hits = store::search(&sessions, &names, &needle, true, || cancel.load(Ordering::Relaxed))
                .into_iter()
                .map(|(i, line)| Hit::session(i, line))
                .collect();
            if tx.send(hits).is_ok() {
                notify();
            }
        });
    }

    fn update(&mut self, data: &Sources<'_>, ctx: &egui::Context) {
        let q = util::clip(&self.input, 200).trim().to_lowercase();
        let now = Instant::now();
        if self.needle.as_ref() != Some(&q) {
            self.pending = None;
            self.selected = 0;
            self.needle = Some(q.clone());
            self.due = (!self.archived && !q.is_empty()).then(|| now + Duration::from_millis(160));
            if self.archived {
                self.results = data
                    .sessions
                    .iter()
                    .filter(|i| i.interactive() && i.data.get("archived") == Some(&json!(true)))
                    .filter(|i| {
                        i.title.to_lowercase().contains(&q) || store::session_project(i).to_lowercase().contains(&q)
                    })
                    .map(|i| Hit::session(i, String::new()))
                    .collect();
                return;
            }
            self.results = store::search(data.sessions, &data.projects.names, &q, false, || false)
                .into_iter()
                .map(|(i, line)| Hit::session(i, line))
                .collect();
            let folders =
                self.projects.get_or_insert_with(|| store::projects(data.sessions, data.projects, data.cwd.as_deref()));
            for g in folders.iter().filter(|g| !g.missing && g.name.to_lowercase().contains(&q)).take(10) {
                if let Some(dir) = &g.path {
                    self.results.push(Hit {
                        label: g.name.clone(),
                        detail: short_path(&dir.to_string_lossy()),
                        line: String::new(),
                        target: Target::Project(dir.clone()),
                    });
                }
            }
            for (target, name, detail) in [
                (Target::Filter, "Filter sessions", "Search projects in the sidebar"),
                (Target::Archived, "Archived conversations", "View and restore"),
                (Target::New, "New conversation", "Start without a project"),
                (Target::Changes, "Changes", "View changes since the last message"),
                (Target::Context, "Context", "Inspect the model's transcript"),
                (Target::Workbench, "Open in workbench", "Files, Git, terminal and previews"),
                (Target::Activity, "Activity", "Running, failed and unread conversations"),
                (Target::Add, "Add a project", "Choose a folder"),
                (Target::ScanRepos, "Scan for Git repositories", "Add multiple projects"),
                (Target::Settings, "Settings", "Appearance and sign-in"),
            ] {
                if !data.started && matches!(target, Target::Changes | Target::Context) {
                    continue;
                }
                if format!("{name} {detail}").to_lowercase().contains(&q) {
                    self.results.push(Hit { target, label: name.into(), detail: detail.into(), line: String::new() });
                }
            }
        }
        if let Some(due) = self.due {
            if due <= now {
                self.due = None;
                self.start(data.sessions, q, data.notify.clone());
            } else {
                ctx.request_repaint_after(due - now);
            }
        }
        if let Some(scan) = &self.pending {
            match scan.rx.try_recv() {
                Ok(mut hits) => {
                    self.pending = None;
                    hits.extend(self.results.drain(..).filter(|h| !matches!(h.target, Target::Open(_))));
                    self.results = hits;
                    self.selected = 0;
                }
                Err(TryRecvError::Disconnected) => self.pending = None,
                Err(TryRecvError::Empty) => {}
            }
        }
    }

    fn move_by(&mut self, delta: isize) {
        self.selected = (self.selected as isize + delta).rem_euclid(self.results.len().max(1) as isize) as usize;
    }

    fn show(&mut self, data: &Sources<'_>, ui: &mut Ui, p: &Palette) -> Option<Target> {
        ui.set_width((ui.ctx().content_rect().width() - 90.).clamp(260., 590.));
        let key = |key| ui.ctx().input_mut(|i| i.consume_key(Modifiers::NONE, key));
        let (previous, next, enter) = (key(Key::ArrowUp), key(Key::ArrowDown), key(Key::Enter));
        let hint =
            if self.archived { "Search archived conversations" } else { "Search sessions, projects and actions" };
        let r = ui.add(
            egui::TextEdit::singleline(&mut self.input)
                .desired_width(f32::INFINITY)
                .hint_text(hint)
                .font(theme::font(15.))
                .margin(egui::Margin::symmetric(10, 8)),
        );
        r.request_focus();
        let moved = previous || next || r.changed() || self.needle.is_none();
        self.update(data, ui.ctx());
        if previous || next {
            self.move_by(if previous { -1 } else { 1 });
        }
        let mut run = None;
        let room = (ui.ctx().content_rect().height() - 190.).clamp(160., 420.);
        ui.add_space(6.);
        overlay_scroll(room).auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 1.;
            let mut group = "";
            for (i, hit) in self.results.iter().enumerate() {
                if group != hit.group() {
                    group = hit.group();
                    group_label(ui, group, p);
                }
                let r = hit.draw(ui, p, self.selected == i);
                if moved && self.selected == i {
                    r.scroll_to_me(None);
                }
                if r.hovered() && ui.input(|i| i.pointer.delta() != egui::Vec2::ZERO) {
                    self.selected = i;
                }
                if r.clicked() || (enter && self.selected == i) {
                    run = Some(hit.target.clone());
                }
            }
        });
        let hint = if self.due.is_some() || self.pending.is_some() {
            "Searching conversations…"
        } else if self.results.is_empty() {
            "No matches"
        } else {
            "↑ ↓ to choose · Enter to open · Esc to close"
        };
        ui.label(RichText::new(hint).font(theme::font(12.)).color(p.muted));
        if run == Some(Target::Archived) {
            *self = Self { archived: true, ..Default::default() };
            return None;
        }
        run
    }
}

struct Sources<'a> {
    sessions: &'a [Info],
    projects: &'a store::WebProjects,
    cwd: Option<PathBuf>,
    notify: &'a Notify,
    started: bool,
}

impl App {
    pub(super) fn find(&self, search: &mut Search, ui: &mut Ui, p: &Palette) -> Option<Target> {
        let data = Sources {
            sessions: &self.sessions,
            projects: &self.settings.projects,
            cwd: self.here(),
            notify: &self.notify,
            started: self.chat().dir.is_some(),
        };
        search.show(&data, ui, p)
    }

    pub(super) fn pick(&mut self, target: Target, ctx: &egui::Context) {
        match target {
            Target::Open(dir) => self.show_session(&dir),
            Target::Project(dir) => self.new_conversation(Some(&dir), ctx),
            Target::New => self.new_conversation(None, ctx),
            Target::Filter => {
                self.sidebar = true;
                self.search = Some(String::new());
                ctx.memory_mut(|m| m.request_focus(Id::unique("search")));
            }
            Target::Settings => self.open_settings(),
            Target::Workbench => self.open_workbench(self.chat().dir.clone().as_deref()),
            Target::Activity => self.open_activity(),
            Target::Changes => self.drawer.select(details::Tab::Changes),
            Target::Context => self.drawer.select(details::Tab::Context),
            Target::Add => self.add_folder(ctx),
            Target::ScanRepos => self.scan_repos(),
            Target::Archived => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pyjson;

    fn fixture(path: &Path) -> Info {
        std::fs::create_dir_all(path.join("log")).unwrap();
        let rows = [
            json!({"kind":"user","text":"<context>hidden</context>\nhello"}),
            json!({"kind":"assistant","text":format!("{}\n{}Maß 世界", "body", "京".repeat(60))}),
            json!({"kind":"reasoning","text":"hidden"}),
            json!({"kind":"user","context_only":true,"text":"hidden"}),
            json!({"kind":"user","text":"erased"}),
            json!({"kind":"assistant","text":"forgotten"}),
            json!({"kind":"rewind","users":1}),
        ];
        let raw = rows.iter().map(|r| pyjson::to_string(r, pyjson::UNICODE)).collect::<Vec<_>>();
        std::fs::write(path.join("log/journal.jsonl"), raw.join("\n")).unwrap();
        let data =
            json!({"title":"First meeting","cwd":path,"project":"work/Notes","interactive":true,"archived":true});
        util::write_json(&path.join("session.json"), &data).unwrap();
        session::info(path).unwrap()
    }

    #[test]
    fn active_lines_including_archives_are_searchable_but_only_in_the_public_conversation() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = [fixture(tmp.path())];
        let find = |q: &str| store::search(&sessions, &Default::default(), q, true, || false);
        assert_eq!(find("maß")[0].1, format!("…{}Maß 世界", "京".repeat(40)));
        assert_eq!(find("hello")[0].1, "hello");
        assert_eq!(find("notes")[0].1, "");
        for q in ["erased", "forgotten", "hidden"] {
            assert!(find(q).is_empty(), "{q}");
        }
        assert!(store::search(&sessions, &Default::default(), "meeting", false, || false).is_empty());
        assert!(store::search(&sessions, &Default::default(), "meeting", true, || true).is_empty());
        let many = vec![sessions[0].clone(); 60];
        assert_eq!(store::search(&many, &Default::default(), "meeting", true, || false).len(), 40);
        set_flag(tmp.path(), "archived", false).unwrap();
        assert!(!flag_of(tmp.path(), "archived"));
    }

    #[test]
    fn stale_scans_are_dropped_and_the_keyboard_can_select_and_open_a_result() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = [fixture(tmp.path())];
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let (send, wake) = mpsc::channel();
        let notify: Notify = Arc::new(move || {
            let _ = send.send(());
        });
        let data =
            Sources { sessions: &sessions, projects: &Default::default(), cwd: None, notify: &notify, started: true };
        let mut search = Search { input: "world".into(), ..Default::default() };
        search.update(&data, &ctx);
        search.due = Some(Instant::now());
        search.update(&data, &ctx);
        let cancelled = search.pending.as_ref().map(|s| s.cancel.clone());
        search.input = "世界".into();
        search.update(&data, &ctx);
        assert!(cancelled.is_none_or(|c| c.load(Ordering::Relaxed)));
        assert!(search.results.is_empty());
        search.due = Some(Instant::now());
        search.update(&data, &ctx);
        while search.pending.is_some() {
            wake.recv_timeout(Duration::from_secs(3)).unwrap();
            search.update(&data, &ctx);
        }
        assert_eq!(search.results.len(), 1);
        assert!(search.results[0].detail.ends_with("Archived"));
        let mut target = None;
        let mut frame = |search: &mut Search, key| {
            let event =
                egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
            let raw = egui::RawInput { events: vec![event], ..Default::default() };
            let mut out = ctx.run_ui(raw, |ui| {
                if let Some(hit) = search.show(&data, ui, &theme::palette(true)) {
                    target = Some(hit);
                }
            });
            out.textures_delta.clear();
        };
        frame(&mut search, Key::Enter);
        assert_eq!(target, Some(Target::Open(tmp.path().into())));
        search.input.clear();
        search.update(&data, &ctx);
        search.move_by(-1);
        assert_eq!(search.selected, search.results.len() - 1);
        search.move_by(1);
        assert_eq!(search.selected, 0);
    }
}
