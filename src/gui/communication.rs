//! Conversation preferences and explicit consent before enabling paid suggestions.
use super::*;

#[derive(Default)]
pub(super) struct Preferences {
    confirming: bool,
    titles: Option<String>,
}

impl Preferences {
    pub(super) fn load() -> Self {
        let settings = session::load_settings();
        Self { confirming: false, titles: session::title_preference(&settings).map(str::to_owned) }
    }

    fn toggle(&mut self, ui: &mut Ui, chat: &mut Chat, key: &str, active: bool, p: &Palette) -> Result<(), String> {
        let (label, detail) = match key {
            "progress_updates" => ("Progress updates", "Brief updates while the model works"),
            "request_user_input" => ("Proactive questions", "Let the model ask you questions while it works"),
            _ => ("Next question", "Suggest a message after a reply · extra request"),
        };
        let mut changed = false;
        detail_row(ui, label, detail, p, |ui| {
            let mut value = if active { "on" } else { "off" }.to_string();
            segmented(ui, &mut value, &[("off", "Off"), ("on", "On")], p);
            changed = (value == "on") != active;
        });
        if key == "next_question" && !active {
            if changed {
                self.confirming = true;
                changed = false;
            }
            if self.confirming {
                Frame::new().inner_margin(Margin::symmetric(14, 8)).show(ui, |ui| {
                    body(
                        ui,
                        "Each suggestion sends recent conversation text to that conversation’s model in a \
                        separate request. This can increase costs. These charges are outside the conversation’s cost \
                        counter. Cancelling cannot undo charges. Suggestions never send themselves.",
                        p,
                    );
                    ui.add_space(6.);
                    ui.horizontal(|ui| {
                        if button(ui, "Cancel", false, p) {
                            self.confirming = false;
                        }
                        if button(ui, "Enable suggestions", true, p) {
                            self.confirming = false;
                            changed = true;
                        }
                    });
                });
            }
        }
        if changed {
            chat.set_communication(key, !active)?;
        }
        Ok(())
    }

    fn controls(&mut self, ui: &mut Ui, chat: &mut Chat, signed_in: bool, p: &Palette) -> Result<(), String> {
        for (key, on) in session::conversation_settings().unwrap_or_default() {
            self.toggle(ui, chat, key, on, p)?;
            hairline(ui, p);
        }
        let hint = if chat.busy() {
            "These apply to every conversation. A running turn keeps the choices it started with."
        } else {
            "These apply to every conversation."
        };
        Frame::new().inner_margin(Margin::symmetric(14, 6)).show(ui, |ui| body(ui, hint, p));
        hairline(ui, p);
        let current = self.titles.as_deref().unwrap_or(session::default_title_mode(signed_in));
        let mut titles = current.to_owned();
        title_picker(ui, &mut titles, p);
        if titles != current {
            session::save_setting("session_titles", json!(titles))?;
            self.titles = Some(titles);
        }
        Ok(())
    }
}

fn title_picker(ui: &mut Ui, titles: &mut String, p: &Palette) {
    let detail = match titles.as_str() {
        "codex" => "GPT-6.2 Sol · ChatGPT plan",
        "off" => "Use the first line of the message",
        _ => "One extra request to the chat model",
    };
    detail_row(ui, "Conversation titles", detail, p, |ui| {
        segmented(ui, titles, &[("auto", "Chat model"), ("codex", "Codex"), ("off", "Off")], p)
    });
}

impl App {
    pub(super) fn communication(&mut self, ui: &mut Ui, p: &Palette) {
        group_label(ui, "Conversation", p);
        group(ui, p, |ui| {
            if let Err(e) = self.preferences.controls(ui, &mut self.open[self.current].chat, self.signed_in, p) {
                self.say(e, true);
            }
            Frame::new().inner_margin(Margin::symmetric(14, 4)).show(ui, |ui| {
                if self.preferences.titles.as_deref() == Some("codex") && !self.signed_in {
                    body(ui, "Sign in with ChatGPT below to generate titles. Until then, chats use the first line.", p);
                } else {
                    body(
                        ui,
                        "With ChatGPT plan access, Codex is the default. It sends excerpts from the first exchange \
                        to GPT-6.2 Sol.",
                        p,
                    );
                }
            });
        });
    }

    pub(super) fn questions(&mut self, ctx: &egui::Context, modal: bool) {
        let now = std::time::Instant::now();
        for (i, row) in self.open.iter_mut().enumerate() {
            let visible = i == self.current;
            let loading = row.imports.busy();
            let wake = self.notify.clone();
            if let Some(delay) = row.chat.update_question(&row.draft, loading, visible, now, wake) {
                ctx.request_repaint_after(delay);
            }
            if visible && !modal && !loading && row.draft.text.is_empty() && row.draft.files.is_empty() {
                question_keys(ctx, &mut row.chat, &mut row.draft);
            }
        }
    }
}

fn question_keys(ctx: &egui::Context, chat: &mut Chat, draft: &mut Draft) {
    let focused = ctx.memory(|m| m.has_focus(view::composer_id()));
    if chat.suggestion().is_none() || !focused {
        return;
    }
    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        chat.dismiss_question();
    } else if ctx
        .input_mut(|i| i.consume_key(Modifiers::NONE, Key::Tab) || i.consume_key(Modifiers::NONE, Key::ArrowRight))
        && chat.accept_question(draft)
    {
        use egui::text::{CCursor, CCursorRange};
        let id = view::composer_id();
        let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
        state.cursor.set_char_range(Some(CCursorRange::one(CCursor::new(draft.text.chars().count()))));
        state.store(ctx, id);
        ctx.memory_mut(|m| m.request_focus(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn title_picker_fits_the_settings_dialog_and_selects_codex() {
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let mut mode = "auto".to_string();
        let mut frame = |events| {
            let mut output = ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| {
                ui.set_width(560.);
                title_picker(ui, &mut mode, &theme::palette(false));
                assert!(ui.min_rect().width() <= 561.);
            });
            output.textures_delta.clear();
            output
        };
        let pos = interaction_tests::text(&frame(vec![]), "Codex").center();
        for pressed in [true, false] {
            frame(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ]);
        }
        frame(vec![]);
        assert_eq!(mode, "codex");
    }

    #[test]
    fn accepting_a_cached_question_edits_the_composer_without_triggering_send() {
        let Some(home) = crate::common::isolated(|_| {}) else { return };
        util::write_json(&home.join("config.json"), &json!({"next_question":true})).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let save = |path: &str, data| util::write_json(&dir.join(path), &data).unwrap();
        save("config.json", json!({"auth":"none", "api_base":"http://127.0.0.1:1"}));
        save(".state/workbench.json", json!({"turn_id":"test", "outcome":"replied"}));
        let words = "Continue with 你好";
        save(".state/suggestion.json", json!({"turn":"test","status":"ready","text":words}));
        let mut chat = Chat::open(dir).unwrap();
        let mut draft = Draft::default();
        let wake: Notify = Arc::new(|| {});
        let now = Instant::now();
        let delay = chat.update_question(&draft, false, true, now, wake.clone()).unwrap();
        chat.update_question(&draft, false, true, now + delay, wake.clone());
        assert_eq!(chat.suggestion(), Some(words));
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        egui_extras::install_image_loaders(&ctx);
        let frame = |key: Option<Key>, chat: &mut Chat, draft: &mut Draft| {
            let events = key
                .into_iter()
                .map(|key| egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                })
                .collect();
            let raw = egui::RawInput { events, ..Default::default() };
            let mut output = ctx.run_ui(raw, |ui| {
                if key.is_none() {
                    ctx.memory_mut(|m| m.request_focus(view::composer_id()));
                }
                question_keys(&ctx, chat, draft);
                let mut actions = Vec::new();
                view::composer(ui, chat, draft, false, &ModelList::default(), Default::default(), &mut actions);
                assert!(actions.is_empty());
            });
            output.textures_delta.clear();
        };
        frame(None, &mut chat, &mut draft);
        for key in [Key::Tab, Key::ArrowRight] {
            frame(Some(key), &mut chat, &mut draft);
            assert_eq!(draft.text, words);
            draft.text.clear();
            frame(None, &mut chat, &mut draft);
        }
        frame(Some(Key::Escape), &mut chat, &mut draft);
        assert!(draft.is_empty() && chat.suggestion().is_none());
    }
}
