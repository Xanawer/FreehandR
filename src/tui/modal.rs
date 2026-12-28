//! Lists, line prompts and password fields share the same alternate screen as the conversation. In particular a
//! question can be active while a worker writes new lines. Its input never passes through the message history.
use super::{drawn_over, fit, paint, width_of, Frame, FullScreen, Input, Key, ScreenLog};
use crate::render::clean;
use crossterm::event::MouseEventKind;
use std::sync::{atomic::AtomicBool, mpsc, Arc};
use std::time::{Duration, Instant};

const PAGE: usize = 10;
const SHORT: usize = 6;
const HINT: &str = "↑↓ move · enter select · esc cancel";

pub type Rows = Vec<(String, String)>;

struct RowMeta {
    label_lower: String,
    detail_lower: String,
    label_width: usize,
    detail_width: usize,
}

pub struct Choices {
    title: String,
    subtitle: String,
    rows: Rows,
    meta: Vec<RowMeta>,
    visible_cache: Vec<usize>,
    max_widths: (usize, usize),
    at: usize,
    filter: String,
    filterable: bool,
    typed: Option<(String, String)>,
    values: Vec<String>,
    actions: Vec<Key>,
    extra_keys: String,
}

#[derive(PartialEq, Debug)]
pub enum Choice {
    Row(usize),
    Typed(String),
    Action(Key, Option<usize>),
    Cancel,
}

fn pad(s: &str, width: usize) -> String {
    format!("{s}{}", " ".repeat(width.saturating_sub(width_of(s))))
}

pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = vec![];
    let mut line = String::new();
    for mut word in text.split(' ') {
        let mut remaining = width_of(word);
        while remaining > width {
            let room = width.saturating_sub(width_of(&line) + usize::from(!line.is_empty()));
            let mut take = 0;
            let mut cells = 0;
            for c in word.chars() {
                let w = super::cell(c).1;
                if cells + w > room && (take != 0 || !line.is_empty()) {
                    break;
                }
                take += c.len_utf8();
                cells += w;
            }
            if !line.is_empty() && take > 0 {
                line.push(' ')
            }
            line += &word[..take];
            rows.push(std::mem::take(&mut line));
            word = &word[take..];
            remaining = remaining.saturating_sub(cells);
        }
        if !line.is_empty() && width_of(&line) + remaining + 1 > width {
            rows.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ')
        }
        line.push_str(word);
    }
    if !line.is_empty() || rows.is_empty() {
        rows.push(line)
    }
    rows
}

fn start_at(pos: usize, count: usize, page: usize) -> usize {
    pos.saturating_sub(page / 2).min(count.saturating_sub(page))
}

fn styled(mark: &str, label: &str, detail: &str, selected: bool, width: usize) -> String {
    if !selected {
        return format!("{mark}{label}{}", paint("2", detail));
    }
    if width == 0 {
        return paint("accent", mark) + &paint("accent.bold", label);
    }
    let used = width_of(mark) + width_of(label) + width_of(detail);
    paint("selected.detail", mark)
        + &paint("selected", label)
        + &paint("selected.detail", detail)
        + &paint("band", &" ".repeat(width.saturating_sub(used)))
}

/// Treat every title and row as untrusted text. A path, remote model name or session title can contain controls.
fn one_line(text: &str) -> String {
    clean(text).replace(['\t', '\n'], " ")
}

impl Choices {
    pub fn new(title: &str, mut rows: Rows) -> Self {
        let mut meta = Vec::with_capacity(rows.len());
        for (label, detail) in &mut rows {
            *label = one_line(label);
            *detail = one_line(detail);
            meta.push(RowMeta {
                label_lower: label.to_lowercase(),
                detail_lower: detail.to_lowercase(),
                label_width: width_of(label),
                detail_width: width_of(detail),
            });
        }
        let visible_cache: Vec<usize> = (0..rows.len()).collect();
        let max_widths = meta.iter().fold((0, 0), |(a, b), m| (a.max(m.label_width), b.max(m.detail_width)));
        Self {
            title: one_line(title),
            subtitle: String::new(),
            rows,
            meta,
            visible_cache,
            max_widths,
            at: 0,
            filter: String::new(),
            filterable: true,
            typed: None,
            values: vec![],
            actions: vec![],
            extra_keys: String::new(),
        }
    }

    pub fn subtitle(mut self, text: &str) -> Self {
        self.subtitle = clean(text);
        self
    }

    pub fn fixed(mut self) -> Self {
        self.filterable = false;
        self
    }

    pub fn initial(mut self, at: usize) -> Self {
        self.at = at.min(self.rows.len().saturating_sub(1));
        self
    }

    pub fn typed(mut self, label: &str, detail: &str) -> Self {
        self.typed = Some((label.into(), detail.into()));
        self.rebuild_visible();
        self
    }

    /// What each row stands for when its label is only a readable name. Typing a value exactly selects its row
    /// instead of offering the same text again as a free-text choice.
    pub fn values(mut self, values: Vec<String>) -> Self {
        self.values = values;
        self.rebuild_visible();
        self
    }

    pub fn actions(mut self, keys: &[Key], hint: &str) -> Self {
        self.actions = keys.to_vec();
        self.extra_keys = hint.to_owned();
        self
    }

    fn rebuild_visible(&mut self) {
        self.visible_cache.clear();
        let find = self.filter.to_lowercase();
        if find.is_empty() {
            self.visible_cache.extend(0..self.rows.len());
        } else {
            for (i, m) in self.meta.iter().enumerate() {
                if m.label_lower.contains(&find) || m.detail_lower.contains(&find) {
                    self.visible_cache.push(i);
                }
            }
        }
        let q = self.filter.trim();
        let listed = self.rows.iter().any(|(label, _)| label == q)
            || self.visible_cache.iter().any(|&i| self.values.get(i).is_some_and(|v| v == q));
        if self.typed.is_some() && !q.is_empty() && !listed {
            self.visible_cache.push(self.rows.len());
        }
        self.max_widths =
            self.visible_cache.iter().map(|&i| self.row_widths(i)).fold((0, 0), |(a, b), (x, y)| (a.max(x), b.max(y)));
    }

    fn row(&self, i: usize) -> (std::borrow::Cow<'_, str>, std::borrow::Cow<'_, str>) {
        if let Some((label, detail)) = self.rows.get(i) {
            return (std::borrow::Cow::Borrowed(label), std::borrow::Cow::Borrowed(detail));
        }
        let (label, detail) = self.typed.as_ref().unwrap();
        (std::borrow::Cow::Owned(label.replace("{}", self.filter.trim())), std::borrow::Cow::Borrowed(detail))
    }

    fn row_widths(&self, i: usize) -> (usize, usize) {
        if let Some(m) = self.meta.get(i) {
            return (m.label_width, m.detail_width);
        }
        let (label, detail) = self.row(i);
        (width_of(&label), width_of(&detail))
    }

    fn input(&mut self, key: Key) -> Option<Choice> {
        let pos = self.visible_cache.iter().position(|i| *i == self.at).unwrap_or_default();
        if self.actions.contains(&key) {
            return Some(Choice::Action(key, self.visible_cache.get(pos).copied().filter(|i| *i < self.rows.len())));
        }
        let mut step = 0isize;
        match key {
            Key::Esc | Key::CtrlC | Key::CtrlD => return Some(Choice::Cancel),
            Key::Enter => {
                return Some(match self.visible_cache.get(pos) {
                    Some(i) if *i == self.rows.len() => Choice::Typed(self.filter.trim().into()),
                    Some(i) => Choice::Row(*i),
                    None => Choice::Cancel,
                })
            }
            Key::Up => step = -1,
            Key::Down => step = 1,
            Key::PageUp => step = -(PAGE as isize),
            Key::PageDown => step = PAGE as isize,
            Key::Mouse(m) if m.kind == MouseEventKind::ScrollUp => step = -1,
            Key::Mouse(m) if m.kind == MouseEventKind::ScrollDown => step = 1,
            Key::Char(c) if self.filterable && !c.is_control() => self.filter.push(c),
            Key::Paste(text) if self.filterable => self.filter.push_str(&one_line(text.trim())),
            Key::Backspace => {
                self.filter.pop();
            }
            Key::ToStart | Key::WordBack => self.filter.clear(),
            _ => return None,
        }
        if step == 0 {
            self.rebuild_visible();
            let q = self.filter.trim();
            let exact = self.visible_cache.iter().find(|&&i| self.values.get(i).is_some_and(|v| v == q));
            if let Some(&i) = exact.filter(|_| !q.is_empty()) {
                self.at = i;
            } else if !self.visible_cache.contains(&self.at) {
                self.at = self.visible_cache.first().copied().unwrap_or(0);
            }
        } else if !self.visible_cache.is_empty() {
            self.at = self.visible_cache[pos.saturating_add_signed(step).min(self.visible_cache.len() - 1)];
        }
        None
    }

    fn frame(&self, width: usize, height: usize) -> Frame {
        let shown = &self.visible_cache;
        let pos = shown.iter().position(|i| *i == self.at).unwrap_or(0);
        let title_width = width.saturating_sub(2).max(1);
        let mut rows = vec![paint("1", &format!(" {}", fit(&self.title, title_width)))];
        let mut hint = HINT.to_owned();
        if !self.extra_keys.is_empty() {
            hint += &format!(" · {}", self.extra_keys);
        }
        if self.filterable {
            hint += &if self.filter.is_empty() {
                " · type to filter".into()
            } else {
                format!(" · filter: {}", self.filter)
            };
        }
        let hint = paint("2", &format!(" {}", fit(&hint, title_width)));
        for para in self.subtitle.lines() {
            rows.extend(wrap(para, title_width).iter().map(|s| paint("2", &format!(" {s}"))));
        }
        rows.push(String::new());
        if shown.is_empty() {
            rows.push(paint("2", "   nothing matches"));
        }
        let (max_label, max_detail) = self.max_widths;
        let short = self.rows.len() + usize::from(shown.contains(&self.rows.len())) <= SHORT;
        let room = width.saturating_sub(4).max(12);
        let stack = max_detail > 0 && short && (max_label + 2 + max_detail > room || max_label > 36);
        let label_w = max_label.min(if stack || max_detail == 0 { room } else { room.saturating_sub(14).max(10) });
        let detail_w = if stack { 0 } else { max_detail.min(room.saturating_sub(label_w + 2)) };
        for &i in shown.iter().skip(start_at(pos, shown.len(), PAGE)).take(PAGE) {
            let (label, detail) = self.row(i);
            let mark = if i == self.at { " ❯ " } else { "   " };
            let lines = if short { wrap(&label, label_w) } else { vec![fit(&label, label_w)] };
            let about =
                if detail_w > 0 { format!("  {}", pad(&fit(&detail, detail_w), detail_w)) } else { String::new() };
            rows.push(styled(mark, &pad(&lines[0], label_w), &about, i == self.at, width));
            for part in &lines[1..] {
                rows.push(styled("", &format!("   {part}"), "", i == self.at, width));
            }
            if stack && !detail.is_empty() {
                for part in wrap(&detail, room - 2) {
                    rows.push(styled("", "", &format!("     {part}"), i == self.at, width));
                }
            }
        }
        if shown.len() > PAGE {
            rows.push(paint("2", &format!("   {} of {}", pos + 1, shown.len())));
        }
        rows.push(String::new());
        if rows.len() + 1 > height {
            rows.truncate(1);
            if !self.subtitle.is_empty() && height >= 6 {
                let text = self.subtitle.split_whitespace().collect::<Vec<_>>().join(" ");
                rows.push(paint("2", &format!(" {}", fit(&text, title_width))));
            }
            let count = height.saturating_sub(rows.len() + 2).max(1);
            for &i in shown.iter().skip(start_at(pos, shown.len(), count)).take(count) {
                let mark = if i == self.at { " ❯ " } else { "   " };
                let label = fit(&self.row(i).0, width.saturating_sub(4).max(1));
                rows.push(styled(mark, &label, "", i == self.at, 0));
            }
            if shown.is_empty() {
                rows.push(paint("2", "   nothing matches"));
            }
            let current = if shown.is_empty() { 0 } else { pos + 1 };
            rows.push(paint("2", &format!(" {current} of {}", shown.len())));
        }
        rows.push(hint);
        Frame { rows, cursor: (0, 0) }
    }

    pub fn choose(mut self, log: &ScreenLog) -> Choice {
        modal(log, false, false, |key, w, h| {
            let got = key.and_then(|k| self.input(k));
            (self.frame(w, h), got)
        })
        .unwrap_or(Choice::Cancel)
    }

    pub fn pick(self, log: &ScreenLog) -> Option<usize> {
        if let Choice::Row(i) = self.choose(log) {
            Some(i)
        } else {
            None
        }
    }
}

/// Draw a question over the log and repaint it on resize and during a live turn.
fn modal<T>(
    log: &ScreenLog,
    cursor: bool,
    animated: bool,
    mut render: impl FnMut(Option<Key>, usize, usize) -> (Frame, Option<T>),
) -> Option<T> {
    let mut screen = FullScreen::over();
    let mut key = None;
    let mut first = true;
    let mut last_size = (0, 0);
    let mut last_ver = u64::MAX;
    loop {
        let (w, h) = screen.size();
        log.reflow(w);
        let ver = log.version();
        let redraw = first || animated || key.is_some() || (w, h) != last_size || ver != last_ver;
        if redraw {
            first = false;
            last_size = (w, h);
            last_ver = ver;
            let (mut frame, outcome) = render(key.take(), w, h.saturating_sub(2).max(4));
            if outcome.is_some() {
                drawn_over();
                return outcome;
            }
            frame.rows.insert(0, String::new());
            frame.cursor = if cursor { (frame.cursor.0 + 1, frame.cursor.1) } else { (0, 0) };
            if screen.draw_composed(log, &frame, (w, h)).is_err() {
                drawn_over();
                return None;
            }
        }
        match screen.key(Some(Duration::from_millis(if animated { 100 } else { 250 }))) {
            Ok(Some(Key::Redraw)) => {
                screen.invalidate();
                first = true;
            }
            Ok(k) => key = k,
            Err(_) => {
                drawn_over();
                return None;
            }
        }
    }
}

fn field(title: &str, subtitle: &str, input: &Input, hidden: bool, width: usize, height: usize) -> Frame {
    let room = width.saturating_sub(2).max(1);
    let mut rows = vec![paint("1", &format!(" {}", fit(&one_line(title), room)))];
    for para in clean(subtitle).lines() {
        rows.extend(wrap(para, room).into_iter().map(|s| paint("2", &format!(" {s}"))));
    }
    rows.truncate(height.saturating_sub(3).max(1));
    rows.push(String::new());
    let value = |s: &str| if hidden { "•".repeat(s.chars().count()) } else { one_line(s) };
    let before = value(&input.text[..input.at]);
    let mut text = before.as_str();
    let mut used = width_of(text);
    while used + 3 >= width && !text.is_empty() {
        let c = text.chars().next().unwrap();
        text = &text[c.len_utf8()..];
        used = used.saturating_sub(crate::rich::char_cells(c));
    }
    let cursor = (rows.len(), 3 + used);
    rows.push(paint("36;1", " › ") + text + &value(&input.text[input.at..]));
    rows.push(String::new());
    let count = if hidden && !input.text.is_empty() {
        format!("{} characters · ", input.text.chars().count())
    } else {
        String::new()
    };
    rows.push(paint("2", &format!(" {count}enter {} · esc cancel", if hidden { "save" } else { "done" })));
    Frame { rows, cursor }
}

pub fn ask(log: &ScreenLog, title: &str, subtitle: &str, default: &str, hidden: bool) -> Option<String> {
    let mut input = Input::new(vec![]);
    input.put(default);
    modal(log, true, false, |key, w, h| {
        let mut got = None;
        match key {
            Some(Key::Enter) => {
                let text = if hidden {
                    input.text.split_whitespace().collect::<String>()
                } else {
                    input.text.trim().to_string()
                };
                got = Some((!text.is_empty()).then_some(text));
            }
            Some(Key::CtrlC | Key::CtrlD | Key::Esc) => got = Some(None),
            Some(Key::Char(c)) if !c.is_control() => input.insert(&c.to_string()),
            Some(Key::Paste(text)) => {
                let sep = if hidden { "" } else { " " };
                input.insert(&one_line(&text.split_whitespace().collect::<Vec<_>>().join(sep)));
            }
            Some(
                k @ (Key::Left
                | Key::Right
                | Key::Home
                | Key::End
                | Key::Backspace
                | Key::Delete
                | Key::ToStart
                | Key::ToEnd
                | Key::WordBack),
            ) => {
                input.edit(k, Instant::now());
            }
            _ => {}
        }
        (field(title, subtitle, &input, hidden, w, h), got)
    })
    .flatten()
}

/// Long operations keep the conversation and an ephemeral progress message on screen. The message disappears
/// on return, so a browser sign-in link does not become part of the log or of the scrollback.
pub fn wait<T: Send + 'static>(
    log: &ScreenLog,
    label: &str,
    work: impl FnOnce(Arc<AtomicBool>, mpsc::Sender<String>) -> T + Send + 'static,
) -> Option<T> {
    use std::sync::atomic::Ordering;
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let (send, read) = mpsc::channel();
    let flag = cancel.clone();
    std::thread::spawn(move || {
        let _ = tx.send(work(flag, send));
    });
    let start = Instant::now();
    let mut notes = vec![];
    let mut wrapped: Vec<String> = vec![];
    let mut wrapped_for = (0usize, 0usize);
    let result = modal(log, false, true, |key, w, h| {
        let got = match rx.try_recv() {
            Ok(v) => Some(Some(v)),
            Err(mpsc::TryRecvError::Disconnected) => Some(None),
            _ if matches!(key, Some(Key::Esc | Key::CtrlC | Key::CtrlD)) => Some(None),
            _ => None,
        };
        for text in read.try_iter() {
            notes.push(clean(&text));
        }
        let wrap_w = w.max(1);
        if wrapped_for != (notes.len(), wrap_w) {
            wrapped.clear();
            for text in &notes {
                for line in text.lines() {
                    wrapped.extend(super::wrap(line, line.len(), wrap_w, 0).0);
                }
            }
            wrapped_for = (notes.len(), wrap_w);
        }
        let skip = wrapped.len().saturating_sub(h.saturating_sub(1));
        let mut rows: Vec<String> = wrapped[skip..].to_vec();
        let elapsed = start.elapsed();
        let spin = ['◜', '◠', '◝', '◞', '◡', '◟'][(elapsed.as_millis() as usize / 125) % 6];
        let time = crate::render::duration(elapsed.as_secs_f64());
        rows.push(format!(" {spin} {label}  {time} · esc to stop waiting"));
        (Frame { rows, cursor: (0, 0) }, got)
    })
    .flatten();
    if result.is_none() {
        cancel.store(true, Ordering::SeqCst);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn long_paths_in_confirmations_remain_readable_to_the_end() {
        assert_eq!(wrap("to /abcdefghij end", 7), vec!["to /abc", "defghij", "end"]);
        assert_eq!(wrap("a 路径名", 4), vec!["a 路", "径名"]);
        assert_eq!(wrap("消息", 1), vec!["消", "息"]);
    }

    #[test]
    fn selecting_a_filtered_label_keeps_the_original_index_and_supports_free_text() {
        let mut p = Choices::new("model", vec![("alpha".into(), "one".into()), ("beta".into(), "two".into())])
            .typed("Use “{}”", "custom")
            .actions(&[Key::CtrlD], "remove");
        p.input(Key::Char('t'));
        assert_eq!(p.input(Key::Enter), Some(Choice::Row(1)));
        assert_eq!(p.input(Key::CtrlD), Some(Choice::Action(Key::CtrlD, Some(1))));
        p.input(Key::Down);
        assert_eq!(p.input(Key::Enter), Some(Choice::Typed("t".into())));
        p.input(Key::Backspace);
        p.input(Key::PageUp);
        assert_eq!(p.input(Key::Enter), Some(Choice::Row(0)));
    }

    #[test]
    fn typing_a_rows_exact_value_selects_it_instead_of_offering_free_text() {
        let rows =
            vec![("Opus 5.5 (high effort)".into(), "opus-5-5-high".into()), ("Opus 5.5".into(), "opus-5-5".into())];
        let mut p =
            Choices::new("Model", rows).values(vec!["opus-5-5-high".into(), "opus-5-5".into()]).typed("Use “{}”", "");
        for c in "opus-5-5".chars() {
            p.input(Key::Char(c));
        }
        assert_eq!(p.visible_cache, [0, 1]);
        assert_eq!(p.input(Key::Enter), Some(Choice::Row(1)));
        p.input(Key::Char('x'));
        assert_eq!(p.visible_cache, [2]);
        assert_eq!(p.input(Key::Enter), Some(Choice::Typed("opus-5-5x".into())));
    }

    #[test]
    fn selection_emphasizes_the_label_and_keeps_the_details_legible() {
        let menu = Choices::new("Select", vec![("one".into(), "first".into()), ("two".into(), "other".into())]);
        let body = menu.frame(80, 20).rows.join("\n");
        assert!(body.contains(&paint("selected", "one")));
        assert!(body.contains(&paint("2", "  other")));
        let compact = menu.frame(25, 4).rows.join("\n");
        assert!(compact.contains(&paint("36;1", "one")));
        assert!(compact.contains(&paint("36", " ❯ ")));
    }

    #[test]
    fn compact_list_keeps_selected_choice_and_cancel_visible() {
        let rows = (0..25).map(|n| (format!("item {n}"), "detail".to_owned())).collect();
        let body = Choices::new("pick", rows).fixed().initial(24).frame(40, 9);
        assert_eq!(body.rows.len(), 9);
        let text = clean(&body.rows.join("\n"));
        assert!(text.contains("❯ item 24") && text.contains("esc cancel") && text.contains("25 of 25"));
    }

    #[test]
    fn hidden_fields_show_only_the_character_count() {
        let mut input = Input::new(vec![]);
        input.put("example");
        let frame = field("Title", "", &input, true, 60, 20);
        let text = frame.rows.join("\n");
        assert!(!text.contains("example") && text.contains("•••••••") && text.contains("7 characters"));
        assert_eq!(frame.cursor.1, 10);
    }
}
