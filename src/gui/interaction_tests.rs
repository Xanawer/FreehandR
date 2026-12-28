//! Exercise the desktop widgets across frames, including pointer travel between layers.
use super::*;
use crate::render;
use egui::{pos2, vec2, Context, Event, FullOutput, Pos2, RawInput};

fn context() -> Context {
    let ctx = Context::default();
    egui_extras::install_image_loaders(&ctx);
    theme::install_fonts(&ctx);
    theme::apply(&ctx, "dark");
    ctx
}

fn frame(ctx: &Context, height: f32, events: Vec<Event>, draw: impl FnMut(&mut Ui)) -> FullOutput {
    let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(900., height)));
    let mut out = ctx.run_ui(RawInput { screen_rect, events, ..Default::default() }, draw);
    out.textures_delta.clear();
    out
}

#[track_caller]
pub(super) fn text(out: &FullOutput, label: &str) -> Rect {
    out.shapes
        .iter()
        .find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text() == label => Some(t.visual_bounding_rect()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing {label}"))
}

fn pointer(pos: Pos2, pressed: bool) -> Vec<Event> {
    let button = egui::PointerButton::Primary;
    vec![Event::PointerMoved(pos), Event::PointerButton { pos, button, pressed, modifiers: Modifiers::NONE }]
}

fn key(key: Key) -> Event {
    Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }
}

// The galley keeps the original text even if it was ellipsized or scrolled out of view.
fn fully_visible(out: &FullOutput, label: &str) -> usize {
    out.shapes
        .iter()
        .filter(|s| {
            let egui::Shape::Text(t) = &s.shape else { return false };
            t.galley.text() == label && !t.galley.elided && s.clip_rect.contains_rect(t.visual_bounding_rect())
        })
        .count()
}

#[test]
fn compact_session_titles_reveal_on_hover_and_keyboard_focus() {
    let title = "Review changes to the project picker and confirm that the selected folder remains visible";
    let row = store::Row { dir: "session".into(), title: title.into(), asked: 0., pinned: false };
    let state = RowState { current: false, busy: false, unread: false, draft: false };
    let short = store::Row { dir: "other".into(), title: "Short".into(), asked: 0., pinned: false };
    for keyboard in [false, true] {
        let ctx = context();
        let mut action = None;
        let mut draw = |time, events| {
            let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(1022., 664.)));
            let mut out = ctx.run_ui(RawInput { screen_rect, time: Some(time), events, ..Default::default() }, |ui| {
                ui.set_width(SIDEBAR - 24.);
                if let Some(click) = session_row(ui, &row, state, 0., &theme::pal(ui), None) {
                    action = Some(click);
                }
                session_row(ui, &short, state, 0., &theme::pal(ui), None);
            });
            out.textures_delta.clear();
            out
        };
        let out = draw(0., vec![]);
        let pos = text(&out, title).center();
        assert_eq!(fully_visible(&out, title), 0);
        let event = if keyboard { key(Key::Tab) } else { Event::PointerMoved(pos) };
        let out = draw(0.1, vec![event]);
        if keyboard {
            assert!(out.platform_output.events.iter().any(|e| e.widget_info().label.as_deref() == Some(title)));
        }
        draw(2.2, vec![]); // tooltips have a sizing pass
        assert_eq!(fully_visible(&draw(2.3, vec![]), title), 1, "keyboard: {keyboard}");
        if keyboard {
            draw(2.4, vec![key(Key::Enter)]);
            draw(2.5, vec![key(Key::Tab)]);
            let out = draw(2.6, vec![]);
            assert_eq!(fully_visible(&out, title), 0);
            assert_eq!(fully_visible(&out, &short.title), 1);
            assert!(matches!(action, Some(Click::Open(dir)) if dir == row.dir));
        } else {
            assert_eq!(fully_visible(&draw(2.4, vec![Event::PointerGone]), title), 0);
        }
    }
}

#[test]
fn conversation_menu_stays_open_until_the_action_is_selected() {
    let ctx = context();
    let row = store::Row { dir: "session".into(), title: "A".into(), asked: 0., pinned: false };
    let state = RowState { current: false, busy: false, unread: false, draft: false };
    let mut action = None;
    let mut draw = |ui: &mut Ui| {
        ui.set_width(240.);
        action = session_row(ui, &row, state, 0., &theme::palette(true), None);
    };
    let more = pos2(225., 14.);
    let item = open_menu(&ctx, &mut draw, more, "Rename…");
    for pressed in [true, false] {
        frame(&ctx, 600., pointer(item, pressed), &mut draw);
    }
    assert!(matches!(action, Some(Click::Menu(dir, _, MenuItem::Rename)) if dir == row.dir));
    assert!(!egui::Popup::is_any_open(&ctx));
}

#[test]
fn project_menu_stays_open_until_the_action_is_selected() {
    let ctx = context();
    let project = store::Project { path: Some("project".into()), name: "A".into(), sessions: vec![], missing: false };
    let mut action = None;
    let mut draw = |ui: &mut Ui| {
        ui.set_width(240.);
        action = project_head(ui, &project, false, false, &theme::palette(true));
    };
    let item = open_menu(&ctx, &mut draw, pos2(228., 14.), "Show in Finder");
    for pressed in [true, false] {
        frame(&ctx, 600., pointer(item, pressed), &mut draw);
    }
    assert!(matches!(action, Some(HeadClick::Reveal)));
    assert!(!egui::Popup::is_any_open(&ctx));
}

fn open_menu(ctx: &Context, mut draw: impl FnMut(&mut Ui), more: Pos2, label: &str) -> Pos2 {
    frame(ctx, 600., vec![Event::PointerMoved(more)], &mut draw);
    for pressed in [true, false] {
        frame(ctx, 600., pointer(more, pressed), &mut draw);
    }
    let menu = frame(ctx, 600., vec![], &mut draw);
    let item = text(&menu, label).center();
    for shape in &menu.shapes {
        if let egui::Shape::Text(t) = &shape.shape {
            assert!(!t.galley.elided, "{}", t.galley.text());
        }
    }
    assert!(egui::Popup::is_any_open(ctx));
    frame(ctx, 600., vec![Event::PointerMoved(pos2(700., 500.))], &mut draw);
    let moved = frame(ctx, 600., vec![Event::PointerMoved(item)], &mut draw);
    assert!(text(&moved, label).contains(item));
    item
}

fn test_app() -> Option<(Context, App)> {
    // App startup records inbox state. Give it its own profile without changing other tests' environment.
    if std::env::var_os("FREEHAND_TEST_DIALOGS").is_none() {
        let home = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("FREEHAND_TEST_DIALOGS", "1")
            .env("FREEHAND_HOME", home.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
        return None;
    }
    let ctx = Context::default();
    let app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None, None);
    Some((ctx, app))
}

#[test]
fn settings_grows_after_rename_and_when_the_window_grows() {
    let Some((ctx, mut app)) = test_app() else { return };
    let mut show = |dialog, height| {
        app.dialog = Some(dialog);
        for _ in 0..3 {
            frame(&ctx, height, vec![], |ui| app.dialogs(ui, &theme::palette(true)));
        }
        ctx.memory(|m| m.area_rect(m.top_modal_layer().unwrap().id).unwrap())
    };
    let rename = show(Dialog::Rename { dir: "session".into(), text: "A".into() }, 820.);
    assert!(rename.height() < 220.);
    for height in [820., 480., 900.] {
        let rect = show(Dialog::Settings, height);
        assert!(rect.height() > height - 120., "Settings too short at {height}: {rect:?}");
        assert!(rect.top() >= 20. && rect.bottom() <= height - 20., "{rect:?}");
    }
}

#[test]
fn token_savings_switches_save_only_the_clicked_choice() {
    let Some((ctx, mut app)) = test_app() else { return };
    app.tuning = tuning::Tuning::load().unwrap();
    app.dialog = Some(Dialog::Settings);
    let mut draw = |ui: &mut Ui| app.dialogs(ui, &theme::palette(true));
    for _ in 0..3 {
        frame(&ctx, 1200., vec![], &mut draw);
    }
    for (label, choice, expected) in [
        ("RTK", "On", (true, false, true)),
        ("PXPipe", "On", (true, true, true)),
        ("Local telemetry", "Off", (true, true, false)),
        ("RTK", "Off", (false, true, false)),
        ("PXPipe", "Off", (false, false, false)),
        ("Local telemetry", "On", (false, false, true)),
    ] {
        let out = frame(&ctx, 1200., vec![], &mut draw);
        let row = text(&out, label).center();
        let target = out
            .shapes
            .iter()
            .find_map(|shape| {
                let egui::Shape::Text(t) = &shape.shape else { return None };
                let center = t.visual_bounding_rect().center();
                (t.galley.text() == choice && (center.y - row.y).abs() < 20.).then_some(center)
            })
            .unwrap();
        for pressed in [true, false] {
            frame(&ctx, 1200., pointer(target, pressed), &mut draw);
        }
        let saved = tuning::Tuning::load().unwrap();
        assert_eq!((saved.rtk, saved.pxpipe, saved.telemetry), expected, "{label} {choice}");
    }
}

#[test]
fn controls_with_the_same_choices_receive_independent_clicks() {
    let ctx = context();
    let mut values = [String::from("off"), String::from("off")];
    let mut draw = |ui: &mut Ui| {
        for value in &mut values {
            segmented(ui, value, &[("off", "Off"), ("on", "On")], &theme::palette(true));
        }
    };
    let out = frame(&ctx, 600., vec![], &mut draw);
    let first = text(&out, "On").center();
    for pressed in [true, false] {
        frame(&ctx, 600., pointer(first, pressed), &mut draw);
    }
    assert_eq!(values, ["on", "off"]);
}

#[test]
fn long_project_lists_leave_the_folder_action_visible() {
    let Some((ctx, mut app)) = test_app() else { return };
    for i in 0..30 {
        let dir = auth::home().join(format!("project-{i}"));
        std::fs::create_dir(&dir).unwrap();
        app.settings.projects.added.push(dir.to_string_lossy().into_owned());
    }
    let mut draw = |ui: &mut Ui| app.work_in(ui, &mut vec![], &theme::pal(ui));
    let out = frame(&ctx, 480., vec![], &mut draw);
    let pos = text(&out, "Work in ").center();
    for pressed in [true, false] {
        frame(&ctx, 480., pointer(pos, pressed), &mut draw);
    }
    let out = frame(&ctx, 480., vec![], &mut draw);
    let choose = text(&out, "Choose a folder…");
    assert!(choose.bottom() <= 480., "{choose:?}");
}

#[test]
fn work_in_reveals_the_checked_project_on_reopen_but_allows_scrolling() {
    let Some((ctx, mut app)) = test_app() else { return };
    for i in 0..30 {
        let dir = auth::home().join(format!("project-{i}"));
        std::fs::create_dir(&dir).unwrap();
        util::write_json(&dir.join("session.json"), &json!({"interactive":true,"cwd":dir})).unwrap();
        app.sessions.push(session::info(&dir).unwrap());
    }
    let name = "project-22";
    app.open[0].chat = Chat::new_in(&auth::home().join(name), true);
    let mut actions = vec![];
    let mut draw = |events| frame(&ctx, 664., events, |ui| app.work_in(ui, &mut actions, &theme::pal(ui)));
    let pos = text(&draw(vec![]), "Work in ").center();
    for pressed in [true, false] {
        draw(pointer(pos, pressed));
    }
    let open = draw(vec![]);
    assert_eq!(fully_visible(&open, name), 2); // trigger and checked row
    let wheel = Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0., 600.),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: Modifiers::NONE,
    };
    draw(vec![Event::PointerMoved(text(&open, "project-20").center()), wheel]);
    for _ in 0..20 {
        draw(vec![]);
    }
    assert_eq!(fully_visible(&draw(vec![]), name), 1);
    draw(vec![escape()]);
    assert!(!egui::Popup::is_any_open(&ctx));
    for pressed in [true, false] {
        draw(pointer(pos, pressed));
    }
    assert_eq!(fully_visible(&draw(vec![]), name), 2);
    draw(vec![escape()]);
    draw(vec![key(Key::Enter)]); // Escape returned focus to the trigger
    assert_eq!(fully_visible(&draw(vec![]), name), 2);
    draw(vec![key(Key::ArrowDown)]);
    draw(vec![]); // egui applies menu arrow focus on the next frame
    assert_eq!(fully_visible(&draw(vec![]), "project-23"), 1);
    draw(vec![key(Key::Enter)]);
    assert_eq!(actions, [Action::WorkIn(Some(auth::home().join("project-23")))]);
}

#[test]
fn secondary_text_is_legible_in_both_themes() {
    use crate::conversation::{Entry, Work};

    fn luminance(c: Color32) -> f32 {
        let [r, g, b, _] = egui::Rgba::from(c).to_array();
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }
    let Some((ctx, mut app)) = test_app() else { return };
    app.open[0].chat.cfg.insert("auth".into(), json!("none"));
    app.models.insert(app.chat().provider(), ModelList::default());
    app.open[0].chat.status = "Status".into();
    app.open[0].chat.conv.entries = vec![
        Entry::Work(Work { started: 0., ended: Some(3.), steps: vec![] }),
        Entry::Reply("Reply".into()),
        Entry::Note { text: "Note".into(), error: false },
    ];
    let row = store::Row { dir: "session".into(), title: "Title".into(), asked: 0., pinned: false };
    let state = RowState { current: true, busy: false, unread: false, draft: false };
    for mode in ["dark", "light"] {
        theme::apply(&ctx, mode);
        let p = theme::palette(mode == "dark");
        let sidebar = frame(&ctx, 664., vec![], |ui| {
            ui.set_width(SIDEBAR - 24.);
            session_row(ui, &row, state, 300., &p, Some("Project"));
        });
        let mut draw = |ui: &mut Ui| eframe::App::ui(&mut app, ui, &mut eframe::Frame::_new_kittest());
        frame(&ctx, 664., vec![], &mut draw); // Let the bottom panel measure the composer.
        let out = frame(&ctx, 664., vec![], &mut draw);
        for (frame, labels, bg) in [
            (&sidebar, &["5m", "Project"][..], p.side.blend(p.press)),
            (&out, &["Worked for 3s", "Note", "Status", "Enter sends · Shift+Enter new line"][..], p.bg),
        ] {
            for &label in labels {
                assert_eq!(fully_visible(frame, label), 1, "{mode} {label}");
                let text = frame
                    .shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Text(t) if t.galley.text() == label => Some(t),
                        _ => None,
                    })
                    .unwrap();
                let style = &text.galley.job.sections[0].format;
                let a = luminance(text.override_text_color.unwrap_or(style.color));
                let b = luminance(bg);
                let contrast = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(contrast >= 4.5, "{mode} {label}: {contrast}:1");
                assert!(style.font_id.size >= 13.0, "{mode} {label}: {:?}", style.font_id);
            }
        }
    }
}

#[test]
fn a_long_first_message_does_not_push_the_composer_controls_off_screen() {
    let Some((ctx, mut app)) = test_app() else { return };
    app.open[0].draft.text = "Many lines of text.\n".repeat(50);
    app.open[0].draft.files.push(crate::chat::Attachment::Local("notes.txt".into()));
    app.open[0].chat.cfg.insert("auth".into(), json!("none"));
    app.models.insert(app.chat().provider(), ModelList::default());
    let mut draw = |ui: &mut Ui| eframe::App::ui(&mut app, ui, &mut eframe::Frame::_new_kittest());
    for height in [480., 600., 665., 820.] {
        frame(&ctx, height, vec![], &mut draw);
        let out = frame(&ctx, height, vec![], &mut draw);
        let hint = text(&out, "Enter sends · Shift+Enter new line");
        assert!(hint.bottom() <= height, "{hint:?}");
    }
}

fn escape() -> Event {
    key(Key::Escape)
}

#[test]
fn escape_and_outside_click_dismiss_a_sidebar_menu() {
    let project = store::Project { path: Some("project".into()), name: "A".into(), sessions: vec![], missing: false };
    for outside in [false, true] {
        let ctx = context();
        let draw = |ui: &mut Ui| {
            ui.set_width(240.);
            assert!(project_head(ui, &project, false, false, &theme::palette(true)).is_none());
        };
        open_menu(&ctx, draw, pos2(228., 14.), "Show in Finder");
        if outside {
            for pressed in [true, false] {
                frame(&ctx, 600., pointer(pos2(600., 300.), pressed), draw);
            }
        } else {
            frame(&ctx, 600., vec![escape()], draw);
        }
        assert!(!egui::Popup::is_any_open(&ctx));
    }
}

#[test]
fn escape_goes_to_the_overlay_instead_of_stopping_the_chat() {
    let ctx = context();
    let popup = Id::unique("test-popup");
    egui::Popup::open_id(&ctx, popup);
    frame(&ctx, 600., vec![escape()], |ui| assert!(!view::stop_shortcut(ui.ctx())));
    egui::Popup::close_id(&ctx, popup);
    frame(&ctx, 600., vec![], |ui| {
        egui::Modal::new(Id::unique("test-dialog")).show(ui.ctx(), |_| {});
    });
    frame(&ctx, 600., vec![escape()], |ui| assert!(!view::stop_shortcut(ui.ctx())));
    frame(&ctx, 600., vec![], |_| {});
    frame(&ctx, 600., vec![escape()], |ui| assert!(view::stop_shortcut(ui.ctx())));
}

#[test]
fn settings_details_align_with_controls_even_for_long_accounts() {
    let ctx = context();
    let p = theme::palette(true);
    for detail in ["An account".into(), "Long account name ".repeat(10)] {
        let out = frame(&ctx, 600., vec![], |ui| {
            ui.set_width(558.);
            detail_row(ui, "ChatGPT plan", &detail, &p, |ui| {
                button(ui, "Sign out", false, &p);
            });
        });
        let label = text(&out, "ChatGPT plan").union(text(&out, &detail));
        let control = text(&out, "Sign out");
        assert!((label.center().y - control.center().y).abs() < 3., "{label:?}, {control:?}");
        assert!(label.right() < control.left() && control.right() < 558., "{label:?}, {control:?}");
    }
}

#[test]
fn projects_plus_offers_single_folder_and_repo_scan() {
    for (label, scan) in [("Add a project folder…", false), ("Scan for Git repositories…", true)] {
        let ctx = context();
        let mut action = None;
        let mut draw = |ui: &mut Ui| {
            ui.set_width(240.);
            action = projects_heading(ui, &theme::palette(true));
        };
        let item = open_menu(&ctx, &mut draw, pos2(228., 15.), label);
        for pressed in [true, false] {
            frame(&ctx, 600., pointer(item, pressed), &mut draw);
        }
        assert!(matches!((action, scan), (Some(Click::ScanRepos), true) | (Some(Click::AddFolder), false)));
        assert!(!egui::Popup::is_any_open(&ctx));
    }
}

#[test]
fn repo_picker_adds_only_checked_projects_and_leaves_the_draft_alone() {
    let Some((ctx, mut app)) = test_app() else { return };
    let root = auth::home().join("code");
    for name in ["api", "org/api", "tools"] {
        std::fs::create_dir_all(root.join(name).join(".git")).unwrap();
    }
    app.open[0].draft.text = "in progress".into();
    let start = || {
        let (tx, rx) = std::sync::mpsc::channel();
        let picker = repo_scan::Picker::start(
            root.clone(),
            HashSet::new(),
            HashSet::new(),
            Arc::new(move || {
                tx.send(()).unwrap();
            }),
        );
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        Dialog::Repos(picker)
    };
    let click = |app: &mut App, label| {
        let mut draw = |ui: &mut Ui| app.dialogs(ui, &theme::palette(true));
        frame(&ctx, 480., vec![], &mut draw);
        let out = frame(&ctx, 480., vec![], &mut draw);
        let pos = text(&out, label).center();
        for pressed in [true, false] {
            frame(&ctx, 480., pointer(pos, pressed), &mut draw);
        }
    };
    app.dialog = Some(start());
    click(&mut app, "Cancel");
    assert!(app.dialog.is_none());
    assert!(store::Settings::load().projects.added.is_empty());
    app.dialog = Some(start());
    click(&mut app, "Clear all");
    click(&mut app, "Add 0 projects");
    click(&mut app, "Select all");
    click(&mut app, "org/api");
    click(&mut app, "Add 2 projects");
    assert!(app.dialog.is_none());
    let saved = store::Settings::load().projects;
    assert_eq!(saved, app.settings.projects);
    assert_eq!(saved.added, [root.join("tools").to_str().unwrap(), root.join("api").to_str().unwrap()]);
    assert_eq!(app.open[app.current].draft.text, "in progress");
}

#[test]
fn project_search_filters_in_place_and_escape_restores_the_list() {
    let Some((ctx, mut app)) = test_app() else { return };
    for name in ["TextKit", "Backend"] {
        let path = auth::home().join(name);
        std::fs::create_dir(&path).unwrap();
        app.settings.projects.added.push(path.display().to_string());
    }
    app.open[0].draft.text = "keep my draft".into();
    app.models.insert(app.chat().provider(), ModelList::default());
    let mut draw =
        |events| frame(&ctx, 700., events, |ui| eframe::App::ui(&mut app, ui, &mut eframe::Frame::_new_kittest()));
    let out = draw(vec![]);
    let search = pos2(SIDEBAR - 56., text(&out, "Projects").center().y);
    draw(vec![Event::PointerMoved(search)]);
    for pressed in [true, false] {
        draw(pointer(search, pressed));
    }
    draw(vec![]);
    let out = draw(vec![Event::Text("KIT".into())]);
    text(&out, "TextKit");
    assert!(!out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == "Backend")));
    draw(vec![escape()]);
    text(&draw(vec![]), "Backend");
    assert_eq!(app.search, None);
    assert_eq!(app.open[0].draft.text, "keep my draft");
}

#[test]
fn desktop_options_persist_independently() {
    let Some((ctx, mut app)) = test_app() else { return };
    assert!(app.settings.working_first && app.settings.keep_running);
    let mut draw = |events| {
        frame(&ctx, 900., events, |ui| {
            ui.set_width(558.);
            app.settings_body(ui, &theme::palette(true));
        })
    };
    for heading in ["Working threads on top", "Keep running after quit"] {
        let out = draw(vec![]);
        let row = text(&out, heading);
        let off = out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == "Off" => {
                    let pos = t.visual_bounding_rect().center();
                    ((pos.y - row.center().y).abs() < 15.).then_some(pos)
                }
                _ => None,
            })
            .unwrap();
        for down in [true, false] {
            draw(pointer(off, down));
        }
        let settings = store::Settings::load();
        assert!(!settings.working_first);
        assert_eq!(settings.keep_running, heading == "Working threads on top");
    }
}

#[test]
fn a_background_thread_appears_once_above_pins_until_its_lock_is_released() {
    let Some((ctx, mut app)) = test_app() else { return };
    let mut lock = None;
    for (name, pinned) in [("Pinned task", true), ("Live task", false)] {
        let dir = session::sessions_dir().join(name);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let meta = json!({"title":name, "cwd":"/work/Project", "interactive":true, "pinned":pinned});
        util::write_json(&dir.join("session.json"), &meta).unwrap();
        util::write_json(&dir.join("messages.json"), &json!([{"time":1.}])).unwrap();
        if !pinned {
            lock = Some(util::FileLock::exclusive(&dir.join(".state/session.lock")).unwrap());
        }
    }
    let redraw = |app: &mut App, active, first| {
        app.refresh();
        let until = std::time::Instant::now() + Duration::from_secs(3);
        while app.inbox.running().len() != active {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
            app.poll();
        }
        app.settings.working_first = first;
        let out = frame(&ctx, 700., vec![], |ui| {
            ui.set_width(240.);
            app.sidebar(ui, &theme::palette(true));
        });
        let live = |s: &&egui::epaint::ClippedShape| {
            matches!(&s.shape, egui::Shape::Text(t)
            if t.galley.text() == "Live task")
        };
        assert_eq!(out.shapes.iter().filter(live).count(), 1);
        text(&out, "Live task").top() < text(&out, "Pinned task").top()
    };
    assert!(redraw(&mut app, 1, true));
    assert!(!redraw(&mut app, 1, false));
    drop(lock);
    assert!(!redraw(&mut app, 0, true));
}

#[test]
fn desktop_model_picker_stars_and_sets_defaults_without_switching_the_chat() {
    let Some((ctx, mut app)) = test_app() else { return };
    let original = "gpt-6.2-sol";
    let preferred = "gpt-6.3-astra";
    session::save_setting("model", json!(original)).unwrap();
    app.model_preferences = model_preferences::ModelPreferences::load();
    let dir = session::create(None, true, &Default::default(), false).unwrap();
    app.show_session(&dir);
    assert_eq!(app.chat().model(), original);
    app.models.insert(
        app.model_source(),
        ModelList { models: vec![original.into(), preferred.into()], ..Default::default() },
    );
    let original_label = models::label(original);
    let preferred_label = models::label(preferred);
    {
        let mut draw = |events| {
            frame(&ctx, 760., events, |ui| {
                ui.add_space(350.);
                ui.set_width(700.);
                let source = app.model_source();
                let o = &mut app.open[app.current];
                let prefs = app.model_preferences.picker(&source, &o.chat.cfg);
                let mut actions = vec![];
                view::composer(ui, &o.chat, &mut o.draft, false, &app.models[&source], prefs, &mut actions);
                app.act(actions, &ctx);
            })
        };
        let chip = text(&draw(vec![]), &original_label).center();
        draw(vec![Event::PointerMoved(chip)]);
        for pressed in [true, false] {
            draw(pointer(chip, pressed));
        }
        let out = draw(vec![]);
        assert!(egui::Popup::is_any_open(&ctx), "chip at {chip:?}");
        let set_default = text(&out, "Set default").center();
        // The star sits to the right of the default button on the same row.
        let star = set_default + vec2(55., 0.);
        for pressed in [true, false] {
            draw(pointer(star, pressed));
        }
        assert!(egui::Popup::is_any_open(&ctx));
        let out = draw(vec![]);
        let preferred_y = text(&out, &preferred_label).center().y;
        assert!(preferred_y < text(&out, "Default").center().y, "Favorites belong at the top");
        assert_eq!(session::load_settings()["model"], original);
        let set_default = text(&out, "Set default").center();
        for pressed in [true, false] {
            draw(pointer(set_default, pressed));
        }
        assert!(egui::Popup::is_any_open(&ctx));
        let out = draw(vec![]);
        assert!((text(&out, "Default").center().y - preferred_y).abs() < 2., "The badge follows the saved default");
    }
    assert_eq!(app.chat().model(), original);
    let restarted = App::new(&eframe::CreationContext::_new_kittest(context()), None, None);
    assert_eq!(restarted.chat().model(), preferred);
    assert_eq!(
        restarted.model_preferences.picker(&app.model_source(), &app.chat().cfg).favorites,
        &[preferred.to_owned()]
    );
    app.open[app.current].chat.set_model(preferred).unwrap();
    app.open[app.current].chat.set_model(original).unwrap();
    assert_eq!(session::load_settings()["model"], preferred, "Choosing a chat model must not override the default");
    app.act(vec![Action::FavoriteModel(preferred.into(), false)], &ctx);
    assert!(model_preferences::ModelPreferences::load()
        .picker(&app.model_source(), &app.chat().cfg)
        .favorites
        .is_empty());
    assert_eq!(session::load_settings()["model"], preferred, "Unstarring must not clear the default");
    let project = tempfile::tempdir().unwrap();
    app.new_conversation(Some(project.path()), &ctx);
    assert_eq!(app.chat().model(), preferred);
}

#[test]
fn a_desktop_chat_cannot_set_a_default_for_a_different_connection() {
    let Some((ctx, mut app)) = test_app() else { return };
    let old = app.chat().cfg.clone();
    session::set_default_provider(crate::runtime::providers::CHAT, &Default::default()).unwrap();
    let current = session::load_settings();
    let mut prefs = model_preferences::ModelPreferences::load();
    assert!(!prefs.picker(&app.model_source(), &old).can_set_default);
    assert!(prefs.set_default(&old, "not-for-this-connection", false).is_err());
    assert_eq!(session::load_settings(), current);
    app.new_conversation(None, &ctx);
    assert!(app.model_preferences.picker(&app.model_source(), &app.chat().cfg).can_set_default);
}

#[test]
fn token_savings_proof_is_private_until_clicked() {
    use crate::runtime::calltrace::{self, Trace};
    use crate::runtime::telemetry::{proof::Anchor, Outcome, Sample, Savings};
    use serde_json::json;
    let Some((ctx, _app)) = test_app() else { return };
    let dir = auth::home().join("sessions/fixture");
    let log = dir.join("log/outputs/t001_c1.txt");
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let original = "fixture contents";
    std::fs::write(&log, format!("$ find fixture\n{original}\n")).unwrap();
    let shown = format!("fixture\n[RTK · full output: {}]", log.display());
    let request = json!({"input":[{"type":"function_call_output","output":format!("{shown}\n[exit 0, 0.0s]")}]});
    Trace::new(&calltrace::trace_dir(&dir)).request(request.as_object().unwrap(), "input", 1, &[]);
    let mut sample = Sample::new(&dir, "rtk");
    sample.anchor = Anchor::result(&log, 40000, &format!("{original}\n"), &shown);
    let mut counts = Savings::default();
    counts.measure(original, &shown);
    sample.record(Outcome::Compressed(counts));
    let mut panel = tuning_stats::Panel::default();
    let mut draw = |events| frame(&ctx, 950., events, |ui| panel.show(ui, Some(&dir), &theme::palette(true)));
    let visible = |out: &FullOutput, label: &str| {
        out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text()==label))
    };
    let mut out = draw(vec![]);
    for (click, next, private) in [
        ("Verify this chat", "View proof", false),
        ("View proof", "Hide proof", true),
        ("Hide proof", "View proof", false),
    ] {
        let pos = text(&out, click).center();
        for pressed in [true, false] {
            draw(pointer(pos, pressed));
        }
        let start = std::time::Instant::now();
        loop {
            out = draw(vec![]);
            if visible(&out, next) {
                break;
            }
            assert!(start.elapsed().as_secs() < 5, "missing {next}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(visible(&out, original), private);
    }
}

#[test]
fn catalog_desktop_distinguishes_chat_services_and_shows_the_saved_models() {
    let Some((_ctx, mut app)) = test_app() else { return };
    let settings = json!({"provider":"openai-chat", "api_base":"https://one.example/v1", "auth":"api_key",
    "active_connection":"one", "connections":{
        "one":{"name":"One", "config":{"provider":"openai-chat","api_base":"https://one.example/v1",
            "auth":"api_key"}, "models":["one-only"]},
        "two":{"name":"Two", "config":{"provider":"openai-chat","api_base":"https://two.example/v1",
            "auth":"api_key"}, "models":["two-only"]}
    }});
    session::write_settings(settings.as_object().unwrap()).unwrap();
    app.open[0].chat = Chat::new_loose(Default::default());
    let source = app.model_source();
    app.open[0].chat.cfg.insert("api_base".into(), json!("https://two.example/v1"));
    app.open[0].chat.cfg.insert("connection_id".into(), json!("two"));
    assert_ne!(source, app.model_source());
    let second = app.model_source();
    app.models_for(&second, false);
    assert_eq!(app.models[&second].models, ["two-only"]);
    assert!(!app.models[&second].loading, "a saved catalog needs no network");
}

fn catalog_frame(ctx: &Context, app: &mut App, events: Vec<Event>) -> FullOutput {
    frame(ctx, 820., events, |ui| {
        ui.add_space(480.);
        ui.set_width(700.);
        let source = app.model_source();
        let o = &mut app.open[app.current];
        let prefs = app.model_preferences.picker(&source, &o.chat.cfg);
        let mut actions = vec![];
        view::composer(ui, &o.chat, &mut o.draft, false, &ModelList::default(), prefs, &mut actions);
        app.act(actions, ctx);
    })
}

#[test]
fn catalog_picker_switches_profiles_without_changing_the_default_or_losing_a_draft() {
    let Some((ctx, mut app)) = test_app() else { return };
    let extra = session::service_settings("abliteration", &[], None).unwrap();
    session::set_default_provider(crate::runtime::providers::CHAT, &extra).unwrap();
    session::save_oauth_profile(auth::oauth::OAuth::OpenCode, false).unwrap();
    let mut settings = session::load_settings();
    let profiles = settings["connections"].as_object_mut().unwrap();
    let go = profiles.iter().find(|(_, p)| p["config"]["auth"] == "opencode").unwrap().0.clone();
    profiles.get_mut(&go).unwrap()["models"] = json!(["deepseek-v4.1-flash", "glm-5.3"]);
    session::write_settings(&settings).unwrap();
    app.new_conversation(None, &ctx);
    app.open[app.current].draft.text = "Unsent".into();
    let mut draw = |events| catalog_frame(&ctx, &mut app, events);
    for label in [
        models::label("abliterated-model-large-flash-v2"),
        "Abliteration AI  ·  Switch connection  ›".into(),
        "OpenCode Go  ·  2 saved".into(),
    ] {
        draw(vec![]); // Allow an above-composer popup to settle after its sizing pass.
        let center = text(&draw(vec![]), &label).center();
        draw(vec![Event::PointerMoved(center)]);
        draw(pointer(center, true));
        draw(pointer(center, false));
    }
    assert_eq!(app.chat().cfg["connection_id"], go);
    assert_eq!(app.chat().cfg["auth"], "opencode");
    assert_eq!(app.open[app.current].draft.text, "Unsent");
    app.act(vec![Action::Model("glm-5.3".into()), Action::WorkIn(Some(auth::home()))], &ctx);
    assert_eq!(app.chat().model(), "glm-5.3");
    assert_eq!(app.chat().cfg["connection_id"], go);
    assert_eq!(settings, session::load_settings());
}

#[test]
fn catalog_preserves_cli_proxy_favorites_without_sharing_with_other_services() {
    let Some((ctx, mut app)) = test_app() else { return };
    session::set_default_provider(crate::runtime::providers::RESPONSES, &crate::models::proxy_preset()).unwrap();
    session::save_setting("app_model_favorites", json!({"cliproxy":["proxy-star"]})).unwrap();
    app.new_conversation(None, &ctx);
    assert_eq!(app.model_preferences.picker(&app.model_source(), &app.chat().cfg).favorites, ["proxy-star"]);
    app.act(vec![Action::FavoriteModel("proxy-star".into(), false)], &ctx);
    assert!(app.model_preferences.picker(&app.model_source(), &app.chat().cfg).favorites.is_empty());
    session::default_oauth(auth::oauth::OAuth::OpenCode).unwrap();
    app.new_conversation(None, &ctx);
    assert!(app.model_preferences.picker(&app.model_source(), &app.chat().cfg).favorites.is_empty());
}

#[test]
fn ongoing_chat_search_asks_before_switching_and_keeps_the_draft() {
    let Some((ctx, mut app)) = test_app() else { return };
    let extra = session::service_settings("abliteration", &[], None).unwrap();
    session::set_default_provider(crate::runtime::providers::CHAT, &extra).unwrap();
    session::save_oauth_profile(auth::oauth::OAuth::OpenCode, false).unwrap();
    let dir = session::create(None, true, &Default::default(), false).unwrap();
    app.show_session(&dir);
    app.open[app.current].draft.text = "Stays here".into();
    let settings = session::load_settings();
    session::remember_models(&[("deepseek-v4.1-flash".into(), "DeepSeek V4.1 Flash 1214".into(), Some(1000000))])
        .unwrap();
    app.model_preferences = model_preferences::ModelPreferences::load();
    let mut draw = |events| catalog_frame(&ctx, &mut app, events);
    for label in [models::label("abliterated-model-large-flash-v2"), "Search models or connections".into()] {
        draw(vec![]); // Allow an above-composer popup to settle after its sizing pass.
        let center = text(&draw(vec![]), &label).center();
        draw(vec![Event::PointerMoved(center)]);
        draw(pointer(center, true));
        draw(pointer(center, false));
    }
    draw(vec![Event::Text("1214".into())]);
    let result = "OpenCode Go · DeepSeek V4.1 Flash 1214";
    let row = text(&draw(vec![]), result).center();
    draw(vec![Event::PointerMoved(row)]);
    draw(pointer(row, true));
    draw(pointer(row, false));
    assert_eq!(app.chat().dir.as_ref(), Some(&dir));
    assert_eq!(app.chat().cfg["auth"], "api_key");
    let mut dialog = |events| frame(&ctx, 820., events, |ui| app.dialogs(ui, &theme::palette(true)));
    dialog(vec![]);
    let switch = text(&dialog(vec![]), "Switch in this chat").center();
    dialog(vec![Event::PointerMoved(switch)]);
    dialog(pointer(switch, true));
    dialog(pointer(switch, false));
    assert_eq!(app.chat().dir.as_ref(), Some(&dir));
    assert_eq!(app.chat().cfg["auth"], "opencode");
    assert_eq!(app.chat().model(), "deepseek-v4.1-flash");
    assert_eq!(app.open[app.current].draft.text, "Stays here");
    let reopened = Chat::open(&dir).unwrap();
    assert_eq!(reopened.cfg["auth"], "opencode");
    assert!(reopened.cfg["api_key_env"].is_null());
    assert_eq!(settings, session::load_settings());
}

#[test]
fn context_meter_opens_its_window_and_leads_to_the_transcript() {
    let Some((ctx, mut app)) = test_app() else { return };
    let dir = session::create(None, true, &Default::default(), false).unwrap();
    app.show_session(&dir);
    let shown = |out: &FullOutput, label: &str| {
        out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == label))
    };
    assert!(!shown(&catalog_frame(&ctx, &mut app, vec![]), "0%"), "nothing to measure before the first request");
    let items = json!([{"role":"user","content":"the question"}, {"role":"assistant","content":"the answer"}]);
    util::write_json(&dir.join("transcript.json"), &items).unwrap();
    let cfg = json!({"context_window":100000}).as_object().unwrap().clone();
    let meta = json!({"last_context_tokens":18000,"input_tokens":40000,"cached_tokens":10000,"output_tokens":2000,
        "cost_usd":0.25});
    app.open[app.current].chat.context = render::ContextUse::of(&cfg, meta.as_object().unwrap());
    let chip = text(&catalog_frame(&ctx, &mut app, vec![]), "18%").center();
    for pressed in [true, false] {
        catalog_frame(&ctx, &mut app, pointer(chip, pressed));
    }
    let start = std::time::Instant::now();
    let out = loop {
        let out = catalog_frame(&ctx, &mut app, vec![]);
        if shown(&out, "You") {
            break out;
        }
        assert!(start.elapsed().as_secs() < 5, "the transcript was not read");
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    for label in ["Context window", "18.0K of 100.0K tokens", "The model", "Free", "82.0K"] {
        text(&out, label);
    }
    text(&out, "Session in 40.0K (25% cached) · out 2.0K · $0.25");
    let look = text(&out, "Look inside the model's context").center();
    for pressed in [true, false] {
        catalog_frame(&ctx, &mut app, pointer(look, pressed));
    }
    assert!(app.drawer.open);
    catalog_frame(&ctx, &mut app, vec![]);
    assert!(!egui::Popup::is_any_open(&ctx));
}

#[test]
fn a_question_is_answered_with_a_click_and_waits_for_every_answer() {
    let Some((ctx, mut app)) = test_app() else { return };
    let ask = serde_json::json!({"id":"r1","wait":true,"questions":[{"title":"Which colour?","options":["Red","Blue"]},
        {"title":"What size?"}]});
    let i = app.current;
    app.open[i].chat.show_question(ask.clone());
    let mut actions = vec![];
    let mut draw = |events: Vec<Event>, app: &mut App| {
        frame(&ctx, 700., events, |ui| view::questions(ui, &mut app.open[i].chat, &mut actions))
    };
    let click = |label: &str, app: &mut App, draw: &mut dyn FnMut(Vec<Event>, &mut App) -> FullOutput| {
        draw(vec![], app);
        let at = text(&draw(vec![], app), label).center();
        draw(vec![Event::PointerMoved(at)], app);
        draw(pointer(at, true), app);
        draw(pointer(at, false), app);
    };
    click("Blue", &mut app, &mut draw);
    assert_eq!(app.open[i].chat.answers(&ask)[0], "Blue");
    click("Send answers", &mut app, &mut draw); // one is still missing
    app.open[i].chat.answers(&ask)[1] = "Large".into();
    click("Send answers", &mut app, &mut draw);
    let sent: Vec<_> = actions
        .into_iter()
        .filter_map(|a| match a {
            view::Action::Answer(id, answers) => Some((id, answers)),
            _ => None,
        })
        .collect();
    assert_eq!(sent, [("r1".to_string(), Some(vec!["Blue".to_string(), "Large".to_string()]))]);
}
