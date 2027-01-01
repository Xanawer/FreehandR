//! Cross-window activity. The worker serializes review updates with refreshes. A review changes only its
//! selected entries in the browser's SQLite map, so it cannot overwrite unrelated sessions or saved drafts.
use super::*;
use crate::conversation::{Entry, Step};
use crate::util::{s, Obj};
use crate::web;
use serde_json::Value;
use std::sync::mpsc::{self, Receiver, Sender};

#[derive(Default, Copy, Clone, Debug, PartialEq)]
enum Filter {
    #[default]
    Running,
    Failed,
    Unread,
    All,
}

const FILTERS: [(Filter, &str, &str); 4] = [
    (Filter::Running, "Running", "Nothing running"),
    (Filter::Failed, "Failed", "Nothing failed"),
    (Filter::Unread, "Needs review", "All caught up"),
    (Filter::All, "All", "No conversations"),
];

#[derive(Clone)]
struct Item {
    dir: PathBuf,
    row: Value,
}

impl Item {
    fn busy(&self) -> bool {
        self.row["busy"] == true
    }

    fn failed(&self) -> bool {
        !self.busy() && matches!(s(&self.row, "status"), "error" | "failed" | "interrupted")
    }

    fn unread(&self) -> bool {
        let updated = self.row["updated"].as_f64().unwrap_or(0.);
        !self.busy() && updated > self.row["seen"].as_f64().unwrap_or(0.) + 1.
    }

    fn matches(&self, filter: Filter) -> bool {
        match filter {
            Filter::Running => self.busy(),
            Filter::Failed => self.failed() && self.unread(),
            Filter::Unread => self.unread(),
            Filter::All => true,
        }
    }

    fn label(&self, local: Option<&Chat>) -> String {
        if let Some(chat) = local {
            return match chat.conv.entries.last() {
                Some(Entry::Reply(_)) => "Writing a reply".into(),
                Some(Entry::Work(w)) => match w.steps.last() {
                    Some(Step::Command { description, command, status: None, .. }) => {
                        if description.is_empty() {
                            command.clone()
                        } else {
                            description.clone()
                        }
                    }
                    Some(Step::Event { text, .. }) => text.clone(),
                    _ => "Working".into(),
                },
                _ => "Working".into(),
            };
        }
        if self.busy() {
            return "Working in another window".into();
        }
        let state = match s(&self.row, "status") {
            "done" | "replied" => "Done",
            "failed" | "error" => "Failed",
            "interrupted" => "Interrupted",
            "" | "idle" => "Idle",
            other => return other.replace('_', " "),
        };
        let summary = s(&self.row, "summary");
        if self.failed() && !summary.is_empty() {
            format!("{state} · {summary}")
        } else {
            state.into()
        }
    }
}

enum Request {
    Refresh(Vec<Info>, HashSet<PathBuf>, Option<PathBuf>),
    Review(Vec<PathBuf>, bool),
    Finished(PathBuf),
    Undo,
}

#[derive(Default)]
struct Reviews {
    undo: Vec<(String, Value, Value)>,
}

impl Reviews {
    fn apply(&mut self, seen: &mut Obj, what: &Request, rows: &[Item]) {
        match what {
            Request::Refresh(infos, _, current) => {
                for info in infos {
                    let time = seen.entry(info.id()).or_insert_with(|| json!(info.updated));
                    if current.as_ref() == Some(&info.path) && time.as_f64().unwrap_or_default() < info.updated {
                        *time = json!(info.updated);
                    }
                }
            }
            Request::Review(paths, remember) => {
                self.undo.clear();
                let paths: HashSet<_> = paths.iter().collect();
                for item in rows.iter().filter(|item| paths.contains(&item.dir)) {
                    let id = s(&item.row, "id").to_string();
                    let time = seen.entry(id.clone()).or_insert(json!(0));
                    let updated = item.row["updated"].as_f64().unwrap_or(0.);
                    let after = json!(updated.max(time.as_f64().unwrap_or(0.)));
                    if *remember {
                        self.undo.push((id, time.clone(), after.clone()));
                    }
                    *time = after;
                }
            }
            Request::Finished(dir) => {
                // The one-second tolerance for external clock skew must not hide a fast local turn.
                if let Some(item) = rows.iter().find(|item| &item.dir == dir) {
                    seen.insert(s(&item.row, "id").into(), json!(0));
                }
            }
            Request::Undo => {
                for (id, before, after) in self.undo.drain(..) {
                    if seen.get(&id) == Some(&after) {
                        seen.insert(id, before);
                    }
                }
            }
        }
    }
}

enum Update {
    Items(Arc<[Item]>),
    Seen(Obj, bool),
    Error(String),
}

fn worker(rx: Receiver<Request>, out: Sender<Update>, notify: Notify) {
    let mut items: Arc<[Item]> = Arc::default();
    let mut reviews = Reviews::default();
    while let Ok(request) = rx.recv() {
        let state = web::update_seen(|seen| reviews.apply(seen, &request, &items));
        let seen = match state {
            Ok(data) => data,
            Err(msg) => {
                if out.send(Update::Error(msg)).is_err() {
                    break;
                }
                notify();
                continue;
            }
        };
        let update = if let Request::Refresh(infos, busy, _) = request {
            let names = crate::projects::Settings::load().projects.names;
            let now = util::now();
            items = infos
                .into_iter()
                .map(|info| {
                    let maybe_external = info.meta.get("status").and_then(Value::as_str) == Some("running")
                        || now - info.updated < 300.0;
                    let active = busy.contains(&info.path)
                        || (maybe_external && util::FileLock::held(&info.path.join(".state/session.lock")));
                    let review = seen.get(&info.id()).cloned().unwrap_or_default();
                    Item { row: web::activity_row(&info, active, review, &names), dir: info.path }
                })
                .collect();
            Update::Items(items.clone())
        } else {
            Update::Seen(seen, !reviews.undo.is_empty())
        };
        if out.send(update).is_err() {
            break;
        }
        notify();
    }
}

pub(super) struct Inbox {
    work: Sender<Request>,
    done: Receiver<Update>,
    items: Arc<[Item]>,
    unread: HashSet<PathBuf>,
    running: HashSet<PathBuf>,
    badge: String,
    undo: bool,
    filter: Option<Filter>,
}

impl Inbox {
    pub(super) fn new(notify: Notify) -> Self {
        let (work, rx) = mpsc::channel();
        let (out, done) = mpsc::channel();
        std::thread::spawn(move || worker(rx, out, notify));
        Self {
            work,
            done,
            items: Arc::default(),
            unread: HashSet::new(),
            running: HashSet::new(),
            badge: String::new(),
            undo: false,
            filter: None,
        }
    }

    fn rebuild_summary(&mut self) {
        self.unread = self.items.iter().filter(|item| item.unread()).map(|i| i.dir.clone()).collect();
        self.running = self.items.iter().filter(|i| i.busy()).map(|i| i.dir.clone()).collect();
        let count = self.unread.len() + self.running.len();
        self.badge = match count {
            0 => String::new(),
            1..=99 => count.to_string(),
            _ => "99+".into(),
        };
    }

    pub(super) fn poll(&mut self) -> Option<String> {
        let mut error = None;
        let mut changed = false;
        while let Ok(update) = self.done.try_recv() {
            changed = true;
            match update {
                Update::Items(items) => self.items = items,
                Update::Seen(map, undo) => {
                    self.undo = undo;
                    for item in Arc::make_mut(&mut self.items) {
                        if let Some(time) = map.get(s(&item.row, "id")) {
                            item.row["seen"] = time.clone();
                        }
                    }
                }
                Update::Error(message) => error = Some(message),
            }
        }
        if changed {
            self.rebuild_summary();
        }
        error
    }

    pub(super) fn open(&mut self, dir: &Path) {
        if self.unread.remove(dir) {
            let count = self.unread.len() + self.running.len();
            self.badge = match count {
                0 => String::new(),
                1..=99 => count.to_string(),
                _ => "99+".into(),
            };
        }
        let _ = self.work.send(Request::Review(vec![dir.into()], false));
    }

    pub(super) fn finished(&self, dir: &Path) {
        let _ = self.work.send(Request::Finished(dir.into()));
    }

    pub(super) fn unread(&self, dir: &Path) -> bool {
        self.unread.contains(dir)
    }

    pub(super) fn running(&self) -> &HashSet<PathBuf> {
        &self.running
    }

    pub(super) fn badge(&self) -> &str {
        &self.badge
    }
}

impl App {
    pub(super) fn refresh_inbox(&mut self) {
        // A just-started turn may not have written its first message yet. Include it in both sidebar and inbox.
        let mut busy = HashSet::new();
        for o in self.open.iter().filter(|o| o.chat.busy()) {
            let Some(dir) = &o.chat.dir else { continue };
            busy.insert(dir.clone());
            if !self.sessions.iter().any(|i| &i.path == dir) {
                if let Some(mut i) = session::info(dir) {
                    i.title = o.chat.title.clone();
                    self.sessions.insert(0, i);
                }
            }
        }
        let request = Request::Refresh(self.sessions.clone(), busy, self.chat().dir.clone());
        let _ = self.inbox.work.send(request);
    }

    pub(super) fn open_activity(&mut self) {
        self.refresh();
        self.inbox.filter = None;
        self.dialog = Some(Dialog::Activity);
    }

    pub(super) fn activity(&mut self, ui: &mut Ui, p: &Palette) -> bool {
        ui.set_width((ui.ctx().content_rect().width() - 100.).clamp(450., 640.));
        let mut close = false;
        ui.horizontal(|ui| {
            title(ui, "Activity", p);
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                close = view::icon_button(ui, "close", 16., 28., p.muted, "Close").clicked();
                if view::icon_button(ui, "refresh", 16., 28., p.muted, "Refresh activity").clicked() {
                    self.refresh();
                }
            });
        });
        let inbox = &mut self.inbox;
        let initial = if !inbox.items.iter().any(Item::busy) && !inbox.unread.is_empty() {
            Filter::Unread
        } else {
            Filter::Running
        };
        let mut filter = inbox.filter.unwrap_or(initial);
        ui.horizontal_wrapped(|ui| {
            for (key, name, _) in FILTERS {
                let n = inbox.items.iter().filter(|i| i.matches(key)).count();
                if ui.selectable_label(filter == key, format!("{name}  {n}")).clicked() {
                    filter = key;
                }
            }
        });
        if !inbox.items.is_empty() {
            inbox.filter = Some(filter);
        }
        hairline(ui, p);
        let mut open = None;
        let mut review = vec![];
        let mut stop_error = None;
        let filtered: Vec<_> = inbox.items.iter().filter(|i| i.matches(filter)).collect();
        let height = (ui.ctx().content_rect().height() - 230.).clamp(140., 460.);
        overlay_scroll(height).id_salt(("activity", filter as u8)).auto_shrink([false, false]).show(ui, |ui| {
            if filtered.is_empty() {
                ui.add_space(28.);
                ui.vertical_centered(|ui| body(ui, FILTERS[filter as usize].2, p));
            }
            for item in &filtered {
                let local = self.open.iter().find(|o| o.chat.busy() && o.chat.dir.as_ref() == Some(&item.dir));
                let response = card(ui, item, local.map(|o| &o.chat), p);
                if response.open {
                    open = Some(item.dir.clone())
                }
                if response.review {
                    review.push(item.dir.clone())
                }
                if response.stop {
                    if let Some(o) = local {
                        stop_error = o.chat.try_stop().err();
                    }
                }
            }
        });
        hairline(ui, p);
        ui.horizontal(|ui| {
            if inbox.undo && button(ui, "Undo review", false, p) {
                let _ = inbox.work.send(Request::Undo);
            }
            if matches!(filter, Filter::Unread | Filter::Failed)
                && !filtered.is_empty()
                && button(ui, "Mark all reviewed", false, p)
            {
                review = filtered.iter().map(|i| i.dir.clone()).collect();
            }
        });
        if !review.is_empty() {
            let _ = inbox.work.send(Request::Review(review, true));
        }
        if let Some(error) = stop_error {
            self.say(error, true);
        }
        if let Some(dir) = open {
            self.show_session(&dir);
            return true;
        }
        if self.inbox.items.iter().any(Item::busy) {
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
        close
    }
}

#[derive(Default)]
struct Card {
    open: bool,
    review: bool,
    stop: bool,
}

fn card(ui: &mut Ui, item: &Item, local: Option<&Chat>, p: &Palette) -> Card {
    let mut action = Card::default();
    let data = &item.row;
    let now = util::now();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 78.), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return action;
    }
    let mut main = rect;
    main.max.x -= 42.;
    let r = ui
        .interact(main, ui.scope_id().with(&item.dir), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if r.hovered() {
        ui.painter().rect_filled(rect, 8., p.hover);
    }
    action.open = r.clicked();
    let color = if item.busy() {
        p.violet
    } else if item.failed() {
        p.red
    } else if item.unread() {
        p.ok
    } else {
        p.faint
    };
    ui.painter().circle_filled(rect.min + egui::vec2(11., 19.), 3.5, color);
    let name = s(data, "title");
    let name = if name.is_empty() { "(no title)" } else { name };
    let model = models::label(s(data, "model"));
    let detail = [s(data, "project"), s(data, "branch"), &model, s(data, "service")]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let state = item.label(local);
    let lines = [
        (name, theme::font_medium(14.), p.ink),
        (&detail, theme::font(12.), p.muted),
        (&state, theme::font(12.5), if item.failed() { p.red } else { p.soft }),
    ];
    for (i, (label, font, ink)) in lines.into_iter().enumerate() {
        let text = label.lines().next().unwrap_or_default();
        let width = main.width() - if i == 0 { 105. } else { 26. };
        let g = ui.fonts_mut(|f| f.layout_job(view::line(text, font, ink, width)));
        ui.painter().galley(rect.min + egui::vec2(24., 9. + i as f32 * 21.), g, ink);
    }
    let when = if item.busy() {
        let since = local.and_then(|c| c.started).or(data["since"].as_f64()).unwrap_or(now);
        let seconds = (now - since).max(0.) as u64;
        format!("{}:{:02}", seconds / 60, seconds % 60)
    } else {
        store::age(now, data["updated"].as_f64().unwrap_or(now))
    };
    ui.painter().text(
        main.right_top() + egui::vec2(-4., 10.),
        egui::Align2::RIGHT_TOP,
        when,
        theme::mono(12.),
        p.muted,
    );
    if local.is_some() || item.unread() {
        let b = Rect::from_center_size(rect.right_center() - egui::vec2(20., 0.), egui::Vec2::splat(28.));
        let r = ui.interact(b, ui.scope_id().with(("action", &item.dir)), Sense::click());
        if r.hovered() {
            ui.painter().rect_filled(b, 6., p.press);
        }
        let (icon, label, ink) =
            if local.is_some() { ("stop", "Stop", p.red) } else { ("check", "Mark reviewed", p.soft) };
        icons::paint(ui, b.shrink(6.), icon, 16., ink);
        if r.on_hover_text(label).clicked() {
            if local.is_some() {
                action.stop = true;
            } else {
                action.review = true;
            }
        }
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(name: &str, status: &str, busy: bool) -> Item {
        Item { dir: name.into(), row: json!({"id":name,"updated":100,"seen":5,"busy":busy,"status":status}) }
    }

    #[test]
    fn reviews_leave_failed_and_unread_tabs_and_undo_respects_another_window() {
        let items =
            vec![sample("one", "failed", false), sample("two", "replied", false), sample("three", "running", true)];
        let counts = FILTERS.map(|(filter, _, _)| items.iter().filter(|i| i.matches(filter)).count());
        assert_eq!(counts, [1, 1, 2, 3]);
        let mut seen = json!({"one":1,"two":23,"three":20}).as_object().unwrap().clone();
        let mut reviews = Reviews::default();
        let request = Request::Review(vec!["one".into(), "two".into()], true);
        reviews.apply(&mut seen, &request, &items);
        assert_eq!(seen["one"].as_f64(), Some(100.));
        let mut reviewed = items[0].clone();
        reviewed.row["seen"] = seen["one"].clone();
        assert!(!reviewed.matches(Filter::Unread));
        assert!(!reviewed.matches(Filter::Failed));
        assert!(reviewed.matches(Filter::All));
        seen.insert("two".into(), json!(135));
        reviews.apply(&mut seen, &Request::Undo, &items);
        assert_eq!(Value::Object(seen), json!({"one":1,"two":135,"three":20}));
    }

    #[test]
    fn activity_cards_fit_the_narrow_dialog_with_long_titles_and_a_running_session() {
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        egui_extras::install_image_loaders(&ctx);
        let mut a = sample("work", "running", true);
        a.row["title"] = json!("長い".repeat(80));
        assert_eq!(a.label(None), "Working in another window");
        let failure = sample("other", "interrupted", false);
        let mut out = ctx.run_ui(Default::default(), |ui| {
            ui.set_width(450.);
            let p = theme::palette(false);
            assert!(!card(ui, &a, None, &p).stop);
            assert!(!card(ui, &failure, None, &p).review);
            assert!(ui.min_rect().width() <= 451.);
        });
        out.textures_delta.clear();
    }
}
