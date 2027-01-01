//! Pending questions use the same draft while a person switches between the card and their message.
use super::modal::wrap;
use super::{fit, paint, width_of, Event, Input, Key, KeyCode, KeyEventKind, KeyModifiers, Outcome};
use crate::{render::clean, util::s};
use crossterm::event::{MouseButton, MouseEventKind};
use serde_json::Value;
use std::time::{Duration, Instant};

const PAUSE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Shortcut {
    Function(u8),
    Control(char),
}

impl Shortcut {
    fn parse(value: &str) -> Option<Self> {
        let text = value.trim().to_ascii_lowercase().replace('+', "-");
        if let Some(n) = text.strip_prefix('f') {
            let key = n.parse::<u8>().ok()?;
            return (matches!(key, 1 | 2 | 4..=24) && !n.starts_with('0')).then_some(Self::Function(key));
        }
        let (modifier, letter) = text.split_once('-')?;
        let c = letter.chars().next()?;
        (matches!(modifier, "ctrl" | "control" | "c")
            && letter.len() == 1
            && c.is_ascii_lowercase()
            && !"mijhcd".contains(c))
        .then_some(Self::Control(c))
    }

    pub(super) fn label(self) -> String {
        match self {
            Self::Function(n) => format!("F{n}"),
            Self::Control(c) => format!("Ctrl-{}", c.to_ascii_uppercase()),
        }
    }

    // Match before translating Ctrl-A to Home etc., so a configured shortcut never takes over the arrow keys.
    pub(super) fn key(self, event: &Event) -> Option<Key> {
        if let Event::Key(k) = event {
            let matched = match self {
                Self::Function(n) => k.code == KeyCode::F(n) && k.modifiers.is_empty(),
                Self::Control(c) => k.code == KeyCode::Char(c) && k.modifiers == KeyModifiers::CONTROL,
            };
            if matched && k.kind != KeyEventKind::Release {
                return Some(Key::F2);
            }
            if k.code == KeyCode::F(2) {
                return None;
            }
        }
        super::key_of(event)
    }
}

#[derive(Default)]
pub(super) struct Layout {
    first: isize,
    cursor: (usize, usize),
    actions: Vec<Action>,
}

#[derive(Clone, Copy)]
enum Action {
    Open,
    Select(usize),
    Page(usize),
    Footer(usize, usize),
}

pub(super) struct Card {
    pub id: String,
    questions: Vec<Value>,
    answers: Vec<String>,
    at: usize,
    focus: usize,
    own: String,
    cursor: usize,
}

impl Card {
    fn new(request: &Value) -> Card {
        let questions = request["questions"].as_array().cloned().unwrap_or_default();
        let mut answers: Vec<String> = request["draft"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| clean(a.as_str().unwrap_or("")).replace('\n', " "))
            .collect();
        answers.resize(questions.len(), String::new());
        let mut card =
            Card { id: s(request, "id").into(), questions, answers, at: 0, focus: 0, own: String::new(), cursor: 0 };
        card.show(0);
        card
    }

    fn drafted(&self) -> bool {
        self.answers.iter().any(|a| !a.trim().is_empty())
    }

    fn options(&self) -> &[Value] {
        self.questions.get(self.at).and_then(|q| q["options"].as_array()).map_or(&[], Vec::as_slice)
    }

    fn review(&self) -> bool {
        self.at == self.questions.len()
    }

    fn typing(&self) -> bool {
        !self.review() && self.focus == self.options().len()
    }

    fn show(&mut self, at: usize) {
        self.at = at;
        self.focus = 0;
        self.own.clear();
        if let Some(text) = self.answers.get(at).filter(|t| !t.is_empty()) {
            if let Some(n) = self.options().iter().position(|v| v == text.as_str()) {
                self.focus = n;
            } else {
                self.focus = self.options().len();
                self.own.clone_from(text);
            }
        }
        self.cursor = self.own.len();
    }

    fn step(&mut self, forward: bool) {
        let pages = self.answers.len() + usize::from(self.answers.len() > 1);
        let to = if forward { self.at + 1 } else { self.at.wrapping_sub(1) };
        if to < pages {
            self.show(to);
        }
    }

    fn confirm(&mut self) -> Result<Option<Outcome>, &'static str> {
        if self.review() {
            if self.focus == 1 {
                return Ok(Some(Outcome::Answer(self.id.clone(), None)));
            }
        } else {
            let answer = self.options().get(self.focus).and_then(Value::as_str).unwrap_or(&self.own).trim();
            if answer.is_empty() {
                return Err("Type an answer, or press esc to cancel");
            }
            self.answers[self.at] = answer.to_string();
            if self.answers.len() > 1 {
                self.show(self.at + 1);
                return Ok(None);
            }
        }
        if let Some(index) = self.answers.iter().position(|a| a.trim().is_empty()) {
            self.show(index);
            return Err("Answer every question first, or press esc to cancel");
        }
        let answers = self.answers.iter().map(|a| a.trim().to_string()).collect();
        Ok(Some(Outcome::Answer(self.id.clone(), Some(answers))))
    }

    fn edit(&mut self, key: Key) {
        let at = self.cursor;
        let text = &mut self.own;
        let before = text[..at].char_indices().next_back().map_or(0, |(i, _)| i);
        let after = text[at..].chars().next().map_or(at, |c| at + c.len_utf8());
        match key {
            Key::Char(c) => {
                text.insert(at, c);
                self.cursor += c.len_utf8();
            }
            Key::Paste(t) => {
                let t = clean(&t).replace('\n', " ");
                text.insert_str(at, &t);
                self.cursor += t.len();
            }
            Key::Backspace => {
                text.replace_range(before..at, "");
                self.cursor = before;
            }
            Key::Delete => text.replace_range(at..after, ""),
            Key::Left => self.cursor = before,
            Key::Right => self.cursor = after,
            Key::Home => self.cursor = 0,
            Key::End => self.cursor = text.len(),
            Key::ToStart => {
                text.replace_range(..at, "");
                self.cursor = 0;
            }
            Key::ToEnd => text.truncate(at),
            Key::WordBack => {
                let kept = text[..at].trim_end().rfind(char::is_whitespace).map_or(0, |i| i + 1);
                text.replace_range(kept..at, "");
                self.cursor = kept;
            }
            _ => {}
        }
    }
}

impl Input {
    pub(crate) fn configure_answer(&mut self, value: Option<&Value>) {
        if let Some(value) = value {
            if let Some(binding) = value.as_str().and_then(Shortcut::parse) {
                self.answer_shortcut = binding;
            } else {
                self.flash("Invalid keys.answer setting. F2 answers.", Duration::from_secs(10), Instant::now());
            }
        }
    }

    pub(crate) fn read_key(&self, wait: Option<Duration>) -> std::io::Result<Option<Key>> {
        let shortcut = (!self.asks.is_empty() && self.find.is_none()).then_some(self.answer_shortcut);
        super::appearance::input_key(wait, shortcut)
    }

    pub(crate) fn try_read_key(&self) -> Option<Key> {
        let shortcut = (!self.asks.is_empty() && self.find.is_none()).then_some(self.answer_shortcut);
        super::appearance::try_input_key(shortcut)
    }

    pub fn sync_asks(&mut self, asks: Vec<Value>) {
        self.sync_at(asks, Instant::now());
    }

    fn sync_at(&mut self, mut asks: Vec<Value>, now: Instant) {
        asks.retain(|r| r["questions"].as_array().is_some_and(|q| !q.is_empty()));
        self.asks = asks;
        for card in [&mut self.card, &mut self.kept_card] {
            if card.as_ref().is_some_and(|c| !self.asks.iter().any(|q| q["id"] == c.id.as_str())) {
                *card = None;
            }
        }
        if self.card.is_none()
            && self.kept_card.is_none()
            && self.find.is_none()
            && self.typed_at.is_none_or(|last| now.saturating_duration_since(last) >= PAUSE)
        {
            self.open_card(None);
        }
    }

    pub fn answer_draft(&self) -> Option<(&str, bool)> {
        self.card.as_ref().or(self.kept_card.as_ref()).map(|c| (c.id.as_str(), c.drafted()))
    }

    pub(crate) fn open_card(&mut self, id: Option<&str>) {
        let request = match id {
            Some(id) => self.asks.iter().find(|q| q["id"] == id),
            None => self.asks.first(),
        };
        let Some(request) = request else { return };
        let kept = self.kept_card.take().filter(|c| c.id == s(request, "id"));
        self.card = Some(kept.unwrap_or_else(|| Card::new(request)));
    }

    pub fn answer_key(&mut self, key: &Key, now: Instant) -> Option<Outcome> {
        if self.find.is_some() {
            return None;
        }
        let click = if let Key::Mouse(mouse) = key {
            if mouse.kind != MouseEventKind::Up(MouseButton::Left) {
                return None;
            }
            let layout = self.card_layout.borrow();
            let row = (mouse.row as isize - layout.first) as usize;
            let action = *layout.actions.get(row)?;
            Some((action, mouse.column as usize))
        } else {
            None
        };
        if self.card.is_none() {
            if *key != Key::F2 && click.is_none() || self.asks.is_empty() {
                if !matches!(key, Key::Mouse(_) | Key::Redraw | Key::PageDown | Key::PageUp) {
                    self.typed_at = Some(now);
                }
                return None;
            }
            self.open_card(None);
            if click.is_none() {
                return Some(Outcome::Edit);
            }
        }
        let card = self.card.as_mut()?;
        let mut confirm = false;
        let mut skip = false;
        let pick = match (click, key) {
            (Some((Action::Page(n), _)), _) => {
                card.show(n);
                None
            }
            (Some((Action::Select(n), _)), _) => Some(n),
            (Some((Action::Open, _)), _) => None,
            (Some((Action::Footer(enter, esc), col)), _) => {
                confirm = col >= 3 && col < enter;
                skip = col >= esc;
                None
            }
            (_, Key::F2 | Key::CtrlC | Key::CtrlD) => {
                self.kept_card = self.card.take();
                return Some(Outcome::Edit);
            }
            (_, Key::F3 | Key::Esc) => {
                skip = true;
                None
            }
            (_, Key::Enter | Key::NewLine) => {
                confirm = true;
                None
            }
            (_, Key::Up | Key::Down) => {
                let count = if card.review() { 2 } else { card.options().len() + 1 };
                let delta = if *key == Key::Up { count - 1 } else { 1 };
                card.focus = (card.focus + delta) % count;
                None
            }
            (_, Key::Tab) => {
                card.step(true);
                None
            }
            (_, Key::BackTab) => {
                card.step(false);
                None
            }
            (_, Key::Left) if !card.typing() || card.cursor == 0 => {
                card.step(false);
                None
            }
            (_, Key::Right) if !card.typing() || card.cursor == card.own.len() => {
                card.step(true);
                None
            }
            (_, Key::Char(c @ '1'..='9')) if !card.typing() => Some(*c as usize - '1' as usize),
            (_, Key::PageUp | Key::PageDown | Key::Redraw | Key::Suspend | Key::Expand) => return None,
            _ => {
                if card.typing() {
                    card.edit(key.clone());
                    if !card.own.is_empty() || !card.options().contains(&Value::String(card.answers[card.at].clone())) {
                        card.answers[card.at].clone_from(&card.own);
                    }
                }
                None
            }
        };
        if let Some(n) = pick {
            if (card.review() && n < 2) || (!card.review() && n <= card.options().len()) {
                card.focus = n;
                confirm = !card.typing();
            }
        }
        if skip {
            return self.card.take().map(|c| Outcome::Answer(c.id, None));
        }
        if confirm {
            match card.confirm() {
                Ok(Some(outcome)) => {
                    self.card = None;
                    return Some(outcome);
                }
                Err(error) => self.flash(error, Duration::from_secs(4), now),
                _ => {}
            }
        }
        Some(Outcome::Edit)
    }

    pub(super) fn position_card(&self, start: usize, rows: usize) -> (usize, usize) {
        let mut layout = self.card_layout.borrow_mut();
        layout.first = self.height as isize - rows as isize + start as isize;
        (start + layout.cursor.0, layout.cursor.1)
    }

    pub(super) fn card_rows(&self, width: usize, most: usize) -> Vec<String> {
        let mut layout = self.card_layout.borrow_mut();
        *layout = Layout::default();
        let Some(request) = self.asks.first() else { return vec![] };
        let open = self.card.is_some();
        let notice;
        let card = if let Some(c) = self.card.as_ref().or(self.kept_card.as_ref()) {
            c
        } else {
            notice = Card::new(request);
            &notice
        };
        let width = width.max(10);
        let room = width.saturating_sub(8).max(1);
        let count = card.questions.len();
        let at = if open { card.at } else { card.at.min(count - 1) };
        let name = if at == count {
            "Review your answers".into()
        } else if count > 1 {
            format!("Question {} of {count}", at + 1)
        } else {
            "Question".into()
        };
        let mut dots = String::new();
        if count > 1 && width_of(&name) + 2 * count + 10 <= width {
            for (i, answer) in card.answers.iter().enumerate() {
                dots += if i == at {
                    "● "
                } else if answer.trim().is_empty() {
                    "○ "
                } else {
                    "✔ "
                };
            }
        }
        let name = fit(&name, width - 9);
        let fill = "─".repeat(width.saturating_sub(width_of(&name) + width_of(&dots) + 9));
        let head = format!(
            "{}{}{}",
            paint("rule", "╭─ "),
            paint("accent.bold", &format!("◆ {name} ")),
            paint("rule", &format!("{fill} {dots}─╮"))
        );
        let mut body = Vec::new();
        let mut focus = (0, 3);
        let mut push = |line: String, action: Action, col: Option<usize>| {
            if let Some(col) = col {
                focus = (body.len(), col);
            }
            let line = super::clip(&line, width - 2);
            let pad = " ".repeat((width - 2).saturating_sub(width_of(&super::strip_marks(&line))));
            let side = paint("rule", "│");
            body.push((format!("{side}{line}{pad}{side}"), action));
        };
        push(String::new(), Action::Open, None);
        let mut listed = 0;
        if at == count {
            for (n, question) in card.questions.iter().enumerate() {
                let title = clean(s(question, "title")).split_whitespace().collect::<Vec<_>>().join(" ");
                push(format!("  {}", paint("dim", &fit(&title, room))), Action::Page(n), None);
                let answer = card.answers[n].trim();
                let line = if answer.is_empty() {
                    paint("warn", "→ not answered yet")
                } else {
                    format!("{} {}", paint("ok", "→"), fit(answer, room.saturating_sub(3)))
                };
                push(format!("  {line}"), Action::Page(n), None);
                push(String::new(), Action::Open, None);
            }
            for (i, label) in ["Submit answers", "Cancel"].iter().enumerate() {
                let on = card.focus == i;
                let line = if on { paint("accent.bold", &format!("  ❯ {label}")) } else { format!("    {label}") };
                push(line, Action::Select(i), on.then_some(3));
            }
        } else {
            let q = &card.questions[at];
            let mut title = wrap(&clean(s(q, "title")), room);
            if !open && title.len() > 3 {
                title.truncate(3);
                title[2] = fit(&format!("{} …", title[2]), room);
            }
            for line in title {
                push(format!("  {}", paint("1", &line)), Action::Open, None);
            }
            let options = q["options"].as_array().map_or(&[][..], Vec::as_slice);
            listed = options.len().min(if open {
                usize::MAX
            } else if self.height >= 24 {
                6
            } else if self.height >= 16 {
                3
            } else {
                0
            });
            if listed > 0 || options.is_empty() {
                push(String::new(), Action::Open, None);
            }
            for (i, v) in options.iter().take(listed).enumerate() {
                let on = open && card.focus == i;
                let number = format!("{}. ", i + 1);
                let label = clean(v.as_str().unwrap_or_default());
                let mut text = label.clone();
                if label == card.answers[at] {
                    text.push_str(" ✔");
                }
                let lines = wrap(&text, room.saturating_sub(number.len() + 2).max(1));
                for (n, line) in lines.iter().enumerate() {
                    let prefix = if n == 0 {
                        format!("  {} {number}", if on { "❯" } else { " " })
                    } else {
                        " ".repeat(4 + number.len())
                    };
                    let line = format!("{prefix}{line}");
                    push(
                        if on { paint("accent.bold", &line) } else { line },
                        Action::Select(i),
                        (on && n == 0).then_some(3),
                    );
                }
            }
            if listed > 0 && listed < options.len() {
                push(paint("dim", &format!("    +{} more", options.len() - listed)), Action::Open, None);
            }
            if open || listed > 0 || options.is_empty() {
                let on = open && card.typing();
                let number = if options.is_empty() { String::new() } else { format!("{}. ", options.len() + 1) };
                let lead = format!("  {} {number}", if on { "❯" } else { " " });
                let left = 1 + width_of(&lead);
                let space = width.saturating_sub(left + 2).max(1);
                let mut before = &card.own[..card.cursor];
                let mut cells = width_of(before);
                while cells >= space && !before.is_empty() {
                    let c = before.chars().next().unwrap();
                    before = &before[c.len_utf8()..];
                    cells = cells.saturating_sub(width_of(c.encode_utf8(&mut [0; 4])));
                }
                let label = if card.own.is_empty() {
                    let hint = if options.is_empty() { "Type your answer" } else { "Type something else" };
                    paint("dim", &fit(hint, space))
                } else {
                    super::clip(&card.own[card.cursor - before.len()..], space)
                };
                push(
                    format!("{}{label}", if on { paint("accent.bold", &lead) } else { lead }),
                    Action::Select(options.len()),
                    on.then_some(left + cells),
                );
            }
        }
        push(String::new(), Action::Open, None);
        let visible = most.max(3) - 2;
        let from = focus.0.saturating_sub(visible.saturating_sub(2)).min(body.len().saturating_sub(visible));
        layout.cursor = (1 + focus.0.saturating_sub(from), focus.1.min(width - 1));
        let mut rows = vec![head];
        layout.actions.push(Action::Open);
        for (line, action) in body.into_iter().skip(from).take(visible) {
            rows.push(line);
            layout.actions.push(action);
        }
        let hint = if open {
            let act = if card.typing() { "enter confirm" } else { "enter select" };
            let pages = if count == 1 {
                ""
            } else if card.typing() {
                " · tab question"
            } else {
                " · ←→ question"
            };
            let text = [
                format!("{act} · ↑↓ move{pages} · esc skip all"),
                format!("{act}{pages} · esc skip all"),
                format!("{act} · esc skip all"),
                "enter · esc".to_owned(),
            ]
            .into_iter()
            .find(|s| width_of(s) + 6 <= width)
            .unwrap_or_else(|| "esc".into());
            layout.actions.push(Action::Footer(
                3 + width_of(text.split('·').next().unwrap().trim()),
                3 + width_of(text.split("esc").next().unwrap()),
            ));
            text
        } else {
            layout.actions.push(Action::Open);
            let suffix = if listed > 0 { " · or click a choice" } else { "" };
            fit(&format!("{} to answer{suffix}", self.answer_shortcut.label()), width - 6)
        };
        let tail = "─".repeat(width.saturating_sub(5 + width_of(&hint)));
        rows.push(paint("rule", "╰─ ") + &paint("dim", &hint) + &paint("rule", &format!(" {tail}╯")));
        rows
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn input() -> Input {
        let mut i = Input::new(vec![]);
        i.text = "my message".into();
        i.sync_asks(vec![json!({"id":"r1","questions":[
            {"title":"Which colour?","options":["Red","Blue"]},{"title":"What size?"}]})]);
        i
    }

    fn press(i: &mut Input, keys: &[Key]) -> Option<Outcome> {
        keys.iter().map(|k| i.answer_key(k, Instant::now())).last().flatten()
    }

    #[test]
    fn questions_open_after_a_typing_pause_and_keep_the_draft_on_return() {
        let mut i = input();
        assert!(i.card.is_some());
        assert_eq!(i.answer_draft(), Some(("r1", false)));
        press(&mut i, &[Key::Down]);
        assert_eq!(i.answer_draft(), Some(("r1", false)), "moving does not answer");
        press(&mut i, &[Key::Enter, Key::Char('L'), Key::F2]);
        let asks = i.asks.clone();
        i.sync_asks(asks);
        assert!(i.card.is_none());
        assert_eq!((i.answer_draft(), i.text.as_str()), (Some(("r1", true)), "my message"));
        assert_eq!(press(&mut i, &[Key::F2, Key::Paste("G\nx".into()), Key::Enter]), Some(Outcome::Edit));
        assert!(i.card_rows(60, 20).join(" ").contains("Review your answers"));
        let sent = press(&mut i, &[Key::Enter]);
        assert_eq!(sent, Some(Outcome::Answer("r1".into(), Some(vec!["Blue".into(), "LG x".into()]))));
    }

    #[test]
    fn an_arriving_question_waits_for_a_pause_and_clicking_selects_exactly_one_choice() {
        let mut i = Input::new(vec![]);
        let at = Instant::now();
        i.answer_key(&Key::Char('x'), at);
        let requests = vec![json!({"id":"q","questions":[{"title":"Choose","options":["Red","Blue"]}]})];
        i.sync_at(requests.clone(), at + Duration::from_millis(999));
        assert!(i.card.is_none());
        i.sync_at(requests, at + PAUSE);
        assert!(i.card.is_some());
        let rows = i.card_rows(60, 20);
        i.position_card(1, rows.len() + 2);
        let row = rows.iter().position(|s| s.contains("Blue")).unwrap() + i.height - rows.len() - 1;
        let click = Key::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 9,
            row: row as u16,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(i.answer_key(&click, at), Some(Outcome::Answer("q".into(), Some(vec!["Blue".into()]))));
    }

    #[test]
    fn custom_shortcuts_leave_navigation_and_interrupts_alone() {
        for key in ["f3", "f25", "Escape", "ctrl-c", "ctrl-d", "c-i", "ctrl+m", "ctrl-j", "ctrl-h"] {
            assert_eq!(Shortcut::parse(key), None);
        }
        assert_eq!(Shortcut::parse(" F4 ").unwrap().label(), "F4");
        let ctrl = Shortcut::parse("Control+A").unwrap();
        let event = |k, m| Event::Key(crossterm::event::KeyEvent::new(k, m));
        assert_eq!(ctrl.key(&event(KeyCode::Home, KeyModifiers::NONE)), Some(Key::Home));
        assert_eq!(ctrl.key(&event(KeyCode::Char('a'), KeyModifiers::CONTROL)), Some(Key::F2));
        assert_eq!(ctrl.key(&event(KeyCode::F(2), KeyModifiers::NONE)), None);
    }

    #[test]
    fn numbers_choose_an_option_and_esc_skips_the_request() {
        let mut i = input();
        press(&mut i, &[Key::Char('2'), Key::Char('3'), Key::Enter]);
        assert_eq!(
            press(&mut i, &[Key::Enter]),
            Some(Outcome::Answer("r1".into(), Some(vec!["Blue".into(), "3".into()])))
        );
        let mut i = input();
        assert_eq!(press(&mut i, &[Key::Esc]), Some(Outcome::Answer("r1".into(), None)));
    }

    #[test]
    fn review_refuses_a_missing_answer_and_leaves_an_explicit_choice_editable() {
        let mut i = input();
        press(&mut i, &[Key::Tab, Key::Char('y'), Key::Enter, Key::Enter]);
        assert!(i.card_rows(60, 20).join(" ").contains("Which colour?"));
        press(&mut i, &[Key::Char('3'), Key::Char('a'), Key::Enter, Key::Tab]);
        assert_eq!(
            press(&mut i, &[Key::Char('1')]),
            Some(Outcome::Answer("r1".into(), Some(vec!["a".into(), "y".into()])))
        );
    }

    #[test]
    fn f3_skips_and_an_answered_request_closes_its_card() {
        let mut i = input();
        assert_eq!(press(&mut i, &[Key::F3]), Some(Outcome::Answer("r1".into(), None)));
        press(&mut i, &[Key::F2]);
        i.sync_asks(vec![]);
        assert!(i.card.is_none() && i.card_rows(60, 20).is_empty());
    }

    #[test]
    fn a_tall_question_fits_the_screen_with_its_choice_and_keys_in_view() {
        let mut i = input();
        let options: Vec<_> = (0..6).map(|n| format!("option {n} {}", "word ".repeat(40))).collect();
        i.sync_asks(vec![json!({"id":"r2","questions":[{"title":"t ".repeat(200),"options":options}]})]);
        press(&mut i, &[Key::Down]);
        let rows = i.card_rows(40, 10);
        assert_eq!(rows.len(), 10);
        assert!(rows.iter().any(|r| r.contains('❯')) && rows[9].contains("enter"), "{rows:#?}");
        assert!(rows.iter().all(|r| width_of(&crate::tui::strip_marks(r)) <= 200));
    }
}
