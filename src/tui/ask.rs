//! The model's questions above the input. In passing they are a notice; F2 gives them the keys, one question at a
//! time, and leaving keeps what was typed.
use super::modal::wrap;
use super::{fit, paint, width_of, Input, Key, Outcome};
use crate::render::clean;
use crate::util::s;
use serde_json::Value;
use std::time::{Duration, Instant};

pub(super) struct Card {
    pub id: String,
    questions: Vec<Value>,
    answers: Vec<String>,
    at: usize,
    pub cursor: usize,
}

impl Card {
    fn new(request: &Value) -> Card {
        let questions = request["questions"].as_array().cloned().unwrap_or_default();
        // A reply that was taken back holds what was answered.
        let mut answers: Vec<String> = request["draft"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| a.as_str().unwrap_or("").replace('\n', " "))
            .collect();
        answers.resize(questions.len(), String::new());
        let cursor = answers.first().map_or(0, String::len);
        Card { id: s(request, "id").into(), questions, answers, at: 0, cursor }
    }

    pub fn drafted(&self) -> bool {
        self.answers.iter().any(|a| !a.trim().is_empty())
    }

    pub fn text(&self) -> &str {
        &self.answers[self.at]
    }

    fn options(&self) -> Vec<&str> {
        self.questions[self.at]["options"].as_array().into_iter().flatten().filter_map(Value::as_str).collect()
    }

    pub fn placeholder(&self) -> &'static str {
        if self.options().is_empty() {
            "Type your answer"
        } else {
            "Choose above, or type your own answer"
        }
    }

    fn show(&mut self, at: usize) {
        self.at = at;
        self.cursor = self.answers[at].len();
    }

    fn set(&mut self, text: &str) {
        self.answers[self.at] = text.into();
        self.cursor = text.len();
    }

    /// The answer line holds nothing the person typed: it is empty, or one of the choices.
    fn picked(&self) -> bool {
        self.text().is_empty() || self.options().contains(&self.text())
    }

    fn step(&mut self, forward: bool) {
        let to = if forward { self.at + 1 } else { self.at.wrapping_sub(1) };
        if to < self.answers.len() {
            self.show(to);
        }
    }

    fn choose(&mut self, down: bool) {
        let options = self.options();
        if options.is_empty() {
            return;
        }
        let n = options.len();
        let at = match options.iter().position(|o| *o == self.text()) {
            Some(i) if down => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
            None if down => 0,
            None => n - 1,
        };
        let text = options[at].to_string();
        self.set(&text);
    }

    fn edit(&mut self, key: Key) {
        let at = self.cursor;
        let text = &mut self.answers[self.at];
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
    /// The open requests now. A card whose request is gone closes.
    pub fn sync_asks(&mut self, asks: Vec<Value>) {
        self.asks = asks;
        for card in [&mut self.card, &mut self.kept_card] {
            if card.as_ref().is_some_and(|c| !self.asks.iter().any(|q| q["id"] == c.id.as_str())) {
                *card = None;
            }
        }
    }

    /// The request being answered and whether anything is typed for it: that one does not expire with the turn.
    pub fn answer_draft(&self) -> Option<(&str, bool)> {
        self.card.as_ref().or(self.kept_card.as_ref()).map(|c| (c.id.as_str(), c.drafted()))
    }

    pub(crate) fn open_card(&mut self, id: Option<&str>) {
        let request = match id {
            Some(id) => self.asks.iter().find(|q| q["id"] == id),
            None => self.asks.first(),
        };
        let Some(request) = request.filter(|r| r["questions"].as_array().is_some_and(|q| !q.is_empty())) else {
            return;
        };
        let kept = self.kept_card.take().filter(|c| c.id == s(request, "id"));
        self.card = Some(kept.unwrap_or_else(|| Card::new(request)));
    }

    /// The keys while a question has them. None: the key is for something else.
    pub fn answer_key(&mut self, key: &Key, now: Instant) -> Option<Outcome> {
        if self.card.is_none() {
            if *key != Key::F2 || self.asks.is_empty() {
                return None;
            }
            self.open_card(None);
            return Some(Outcome::Edit);
        }
        if matches!(key, Key::Mouse(_) | Key::PageUp | Key::PageDown | Key::Redraw | Key::Suspend | Key::Expand) {
            return None;
        }
        let card = self.card.as_mut().unwrap();
        match key {
            Key::Esc | Key::F2 | Key::CtrlC | Key::CtrlD => self.kept_card = self.card.take(),
            Key::F3 => return self.card.take().map(|c| Outcome::Answer(c.id, None)),
            Key::Enter | Key::NewLine => {
                if card.text().trim().is_empty() {
                    let note = "Choose or type an answer; F3 skips the request";
                    self.flash(note, Duration::from_secs(4), now);
                    return Some(Outcome::Edit);
                }
                // The next one without an answer, the earlier ones last.
                let n = card.answers.len();
                let mut rest = (card.at + 1..card.at + n).map(|i| i % n);
                if let Some(next) = rest.find(|&i| card.answers[i].trim().is_empty()) {
                    card.show(next);
                    return Some(Outcome::Edit);
                }
                return self.card.take().map(|c| Outcome::Answer(c.id, Some(c.answers)));
            }
            Key::Up => card.choose(false),
            Key::Down => card.choose(true),
            // An arrow moves between the questions unless it has somewhere to go in what the person typed.
            Key::Tab => card.step(true),
            Key::BackTab => card.step(false),
            Key::Left if card.picked() || card.cursor == 0 => card.step(false),
            Key::Right if card.picked() || card.cursor == card.text().len() => card.step(true),
            other => card.edit(other.clone()),
        }
        Some(Outcome::Edit)
    }

    /// The question above the input, in at most `most` rows.
    pub(super) fn card_rows(&self, width: usize, most: usize) -> Vec<String> {
        let own;
        let (card, open) = match (&self.card, &self.kept_card, self.asks.first()) {
            (Some(c), _, _) => (c, true),
            (_, Some(c), Some(first)) if first["id"] == c.id.as_str() => (c, false),
            (_, _, Some(first)) if first["questions"].as_array().is_some_and(|q| !q.is_empty()) => {
                own = Card::new(first);
                (&own, false)
            }
            _ => return vec![],
        };
        let (n, room) = (card.questions.len(), width.saturating_sub(4).max(16));
        let mut head = paint("accent.bold", " ◆ Question for you");
        if n > 1 {
            head += &paint("2", &format!("  {} of {n}", card.at + 1));
        }
        if !open {
            head += &paint("2", " · F2 to answer");
        }
        let mut rows = vec![super::clip(&head, width)];
        let mut title = wrap(&clean(s(&card.questions[card.at], "title")), room);
        if !open && title.len() > 3 {
            title.truncate(3); // in passing it is a notice, not the whole card
            title[2] = fit(&format!("{} …", title[2]), room);
        }
        rows.extend(title.iter().map(|line| format!("   {}", paint("1", line))));
        if !open {
            return rows;
        }
        let mut mark = 0;
        for option in card.options() {
            let on = option == card.text();
            if on {
                mark = rows.len();
            }
            for (i, line) in wrap(&clean(option), room - 2).into_iter().enumerate() {
                let lead = if on && i == 0 { paint("accent", "   ❯ ") } else { "     ".into() };
                rows.push(lead + &if on { paint("accent.bold", &line) } else { line });
            }
        }
        let left = card.answers.iter().enumerate().any(|(i, a)| i != card.at && a.trim().is_empty());
        // Each key in full, shorter and shortest: the longest line that fits is the one shown.
        let keys: [[&str; 3]; 5] = [
            if n > 1 { ["←→ question", "←→", "←→"] } else { [""; 3] },
            if card.options().is_empty() {
                ["type your answer", "type", "type"]
            } else {
                ["↑↓ choose or type your own", "↑↓ or type", "↑↓"]
            },
            [if left { "enter next" } else { "enter send" }; 3],
            if n > 1 { ["f3 skip all", "f3 skip", "f3 skip"] } else { ["f3 skip"; 3] },
            ["esc back", "esc", "esc"],
        ];
        let line = |i: usize| keys.iter().map(|k| k[i]).filter(|k| !k.is_empty()).collect::<Vec<_>>().join(" · ");
        let hint = (0..3).map(line).find(|l| width_of(l) <= room).unwrap_or_else(|| fit(&line(2), room));
        let hint = format!("   {}", paint("2", &hint));
        // On a low screen the choice stays in view, and the keys always do.
        let most = most.max(3);
        if rows.len() + 1 > most {
            let from = mark.saturating_sub(1).min(rows.len() + 1 - most);
            rows = rows.into_iter().skip(from).take(most - 1).collect();
        }
        rows.push(hint);
        rows
    }

    /// The answer being typed: its row and the cursor's column.
    pub(super) fn answer_row(&self, width: usize) -> Option<(String, usize)> {
        let card = self.card.as_ref()?;
        let prompt = paint("accent.bold", "› ");
        if card.text().is_empty() {
            return Some((prompt + &paint("2", &fit(card.placeholder(), width.saturating_sub(2))), 2));
        }
        // One line: what is before the cursor scrolls out on the left.
        let room = width.saturating_sub(3).max(1);
        let mut start = 0;
        while width_of(&card.text()[start..card.cursor]) > room {
            start += card.text()[start..].chars().next().map_or(1, char::len_utf8);
        }
        let shown = &card.text()[start..];
        Some((super::clip(&(prompt + shown), width), 2 + width_of(&card.text()[start..card.cursor])))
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
    fn a_question_is_a_notice_until_f2_and_leaves_the_message_alone() {
        let mut i = input();
        assert_eq!(i.answer_key(&Key::Char('x'), Instant::now()), None);
        assert!(i.card_rows(60, 20)[0].contains("F2 to answer"));
        press(&mut i, &[Key::F2, Key::Down, Key::Down]);
        assert_eq!(i.card.as_ref().unwrap().text(), "Blue");
        assert_eq!(press(&mut i, &[Key::Enter]), Some(Outcome::Edit)); // on to the next question
        press(&mut i, &[Key::Char('L'), Key::Esc]);
        assert_eq!((i.answer_draft(), i.text.as_str()), (Some(("r1", true)), "my message"));
        let sent = press(&mut i, &[Key::F2, Key::Paste("G\nx".into()), Key::Enter]);
        assert_eq!(sent, Some(Outcome::Answer("r1".into(), Some(vec!["Blue".into(), "LG x".into()]))));
    }

    #[test]
    fn f3_skips_and_an_answered_request_closes_its_card() {
        let mut i = input();
        assert_eq!(press(&mut i, &[Key::F2, Key::F3]), Some(Outcome::Answer("r1".into(), None)));
        press(&mut i, &[Key::F2]);
        i.sync_asks(vec![]);
        assert!(i.card.is_none() && i.card_rows(60, 20).is_empty());
    }

    #[test]
    fn a_tall_question_fits_the_screen_with_its_choice_and_keys_in_view() {
        let mut i = input();
        let options: Vec<_> = (0..6).map(|n| format!("option {n} {}", "word ".repeat(40))).collect();
        i.sync_asks(vec![json!({"id":"r2","questions":[{"title":"t ".repeat(200),"options":options}]})]);
        press(&mut i, &[Key::F2, Key::Up]);
        let rows = i.card_rows(40, 10);
        assert_eq!(rows.len(), 10);
        assert!(rows.iter().any(|r| r.contains('❯')) && rows[9].contains("enter send"), "{rows:#?}");
        assert!(rows.iter().all(|r| width_of(&crate::tui::strip_marks(r)) <= 200));
    }
}
