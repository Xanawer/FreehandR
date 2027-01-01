//! Normal mode is local to the composer. Search, pickers and secret prompts always take ordinary input.
use super::{Input, Key};
use crate::inputs::span;
use std::collections::{HashMap, VecDeque};
use std::ops::Range;

#[derive(Default)]
pub(super) struct Vim {
    pub(super) on: bool,
    pub(super) normal: bool,
    count: usize,
    operator: Option<(char, usize)>,
    waiting: Option<char>,
    register: Option<char>,
    registers: HashMap<char, (String, bool)>,
    undo: VecDeque<(String, usize)>,
    redo: Vec<(String, usize)>,
}

impl Vim {
    fn reset(&mut self) {
        self.count = 0;
        self.operator = None;
        self.waiting = None;
        self.register = None;
    }

    pub(super) fn submitted(&mut self) {
        self.reset();
        self.normal = false;
        self.undo.clear();
        self.redo.clear();
    }
}

fn class(c: char, big: bool) -> usize {
    if c.is_whitespace() {
        0
    } else if big || c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

fn next(s: &str, i: usize) -> usize {
    i + s[i..].chars().next().map_or(0, char::len_utf8)
}

fn prev(s: &str, i: usize) -> usize {
    s[..i].char_indices().next_back().map_or(0, |(i, _)| i)
}

fn word(s: &str, mut i: usize, motion: char) -> usize {
    let kind = |i| s[i..].chars().next().map_or(3, |c| class(c, motion.is_uppercase()));
    match motion.to_ascii_lowercase() {
        'b' => {
            while i > 0 && kind(prev(s, i)) == 0 {
                i = prev(s, i);
            }
            let before = kind(prev(s, i));
            while i > 0 && kind(prev(s, i)) == before {
                i = prev(s, i);
            }
        }
        'w' => {
            let first = kind(i);
            while i < s.len() && kind(i) == first {
                i = next(s, i);
            }
            while i < s.len() && kind(i) == 0 {
                i = next(s, i);
            }
        }
        _ => {
            i = next(s, i);
            while i < s.len() && kind(i) == 0 {
                i = next(s, i);
            }
            let first = kind(i);
            while i < s.len() && kind(next(s, i)) == first {
                i = next(s, i);
            }
        }
    }
    i
}

impl Input {
    pub fn set_vim(&mut self, on: bool) {
        self.vim = Vim { on, ..Vim::default() };
    }

    pub fn vim(&self) -> bool {
        self.vim.on
    }

    fn vi_save(&mut self) {
        if self.vim.undo.back().is_some_and(|(s, _)| s == &self.text) {
            return;
        }
        self.vim.undo.push_back((self.text.clone(), self.at));
        self.vim.redo.clear();
        while self.vim.undo.len() > 100
            || self.vim.undo.len() > 1 && self.vim.undo.iter().map(|(s, _)| s.len()).sum::<usize>() > 8_000_000
        {
            self.vim.undo.pop_front();
        }
    }

    fn normal_cursor(&mut self) {
        if self.at != self.line_start() && self.at == self.line_end() {
            self.at = self.prev_char();
        }
    }

    fn vi_apply(&mut self, op: char, range: Range<usize>, lines: bool) {
        if range.is_empty() && op != 'c' {
            return;
        }
        let mut range = span(&self.text, range);
        let contents = self.text[range.clone()].to_owned();
        if !contents.is_empty() {
            let reg = self.vim.register.unwrap_or('"');
            self.vim.registers.insert(reg, (contents, lines));
        }
        if op == 'y' {
            return;
        }
        self.vi_save();
        if lines
            && op == 'd'
            && range.end == self.text.len()
            && range.start > 0
            && !self.text[range.clone()].ends_with('\n')
        {
            range.start -= 1;
        }
        if lines && op == 'c' && self.text[range.clone()].ends_with('\n') {
            range.end -= 1;
        }
        self.remove(range);
        self.vim.normal = op != 'c';
    }

    fn vi_paste(&mut self, after: bool, count: usize) {
        let Some((text, lines)) = self.vim.registers.get(&self.vim.register.unwrap_or('"')).cloned() else { return };
        self.vi_save();
        let count = count.min(8_000_000 / text.len().max(1)).max(1);
        if lines {
            self.at = if after { self.line_end() } else { self.line_start() };
            let start = self.at + usize::from(after);
            let body = text.strip_suffix('\n').unwrap_or(&text);
            let chunk = if after { format!("\n{body}") } else { format!("{body}\n") };
            self.insert(&chunk.repeat(count));
            self.at = start;
        } else {
            if after && self.at < self.line_end() {
                self.at = self.next_char();
            }
            self.insert(&text.repeat(count));
            self.at = self.prev_char();
        }
    }

    fn vi_insert(&mut self, key: char) {
        self.vi_save();
        match key {
            'a' if self.at < self.line_end() => self.at = self.next_char(),
            'I' => self.at = self.first_nonspace(),
            'A' => self.at = self.line_end(),
            'O' => {
                self.at = self.line_start();
                self.insert("\n");
                self.at -= 1;
            }
            'o' => {
                self.at = self.line_end();
                self.insert("\n");
            }
            _ => {}
        }
        self.vim.normal = false;
        self.menu_closed = false;
    }

    fn first_nonspace(&self) -> usize {
        let line = &self.text[self.line_start()..self.line_end()];
        self.line_end() - line.trim_start().len()
    }

    fn vi_lines(&mut self, n: usize) -> Range<usize> {
        let start = self.line_start();
        let to = self.text[start..].match_indices('\n').nth(n - 1).map_or(self.text.len(), |(i, _)| start + i + 1);
        start..to
    }

    fn vi_motion(&mut self, key: char, count: usize, op: Option<char>) {
        let here = self.at;
        let mut inclusive = false;
        let mut linewise = false;
        match key {
            '0' => self.at = self.line_start(),
            '^' | '_' => self.at = self.first_nonspace(),
            '$' => self.at = self.line_end(),
            'h' | 'l' => {
                let end = if key == 'h' { self.line_start() } else { self.line_end() };
                for _ in 0..count {
                    if self.at == end {
                        break;
                    }
                    self.at = if key == 'h' { self.prev_char() } else { self.next_char() };
                }
            }
            'j' | 'k' => {
                for _ in 0..count {
                    if !self.vertical(key == 'k') {
                        if op.is_none() {
                            self.history_step(key == 'k');
                        }
                        break;
                    }
                }
                linewise = true;
            }
            'G' | 'g' => {
                self.at = if key == 'G' && self.vim.count == 0 {
                    self.text.len()
                } else if count == 1 {
                    0
                } else {
                    self.text.match_indices('\n').nth(count - 2).map_or(self.text.len(), |(i, _)| i + 1)
                };
                self.at = self.first_nonspace();
                linewise = true;
            }
            'w' | 'b' | 'e' | 'W' | 'B' | 'E' => {
                let change = op == Some('c')
                    && matches!(key, 'w' | 'W')
                    && self.text[self.at..].chars().next().is_some_and(|c| !c.is_whitespace());
                let key = if change {
                    if key == 'W' {
                        'E'
                    } else {
                        'e'
                    }
                } else {
                    key
                };
                inclusive = matches!(key, 'e' | 'E');
                for n in 0..count {
                    let current = self.at;
                    if change && n == 0 && self.text[self.at..].chars().nth(1).is_none_or(char::is_whitespace) {
                        continue;
                    }
                    self.at = word(&self.text, current, key);
                    if current == self.at {
                        break;
                    }
                }
                if op.is_some() && matches!(key, 'w' | 'W') && self.at > here && self.text[here..self.at].contains('\n')
                {
                    self.at = here + self.text[here..self.at].trim_end().len();
                }
            }
            _ => return,
        }
        if let Some(op) = op {
            let mut start = here.min(self.at);
            let mut end = here.max(self.at);
            if linewise {
                start = self.text[..start].rfind('\n').map_or(0, |i| i + 1);
                end = self.text[end..].find('\n').map_or(self.text.len(), |i| end + i + 1);
            } else if inclusive {
                end = next(&self.text, end);
            }
            self.at = here;
            self.vi_apply(op, start..end, linewise);
        }
    }

    fn vi_key(&mut self, key: char) {
        let op = self.vim.operator.map(|(op, _)| op);
        let n = self.vim.count.max(1).saturating_mul(self.vim.operator.map_or(1, |(_, n)| n)).min(100_000);
        if let Some(waiting) = self.vim.waiting.take() {
            match waiting {
                '"' => {
                    if key.is_ascii_alphanumeric() || key == '"' {
                        self.vim.register = Some(key);
                    }
                    return;
                }
                'g' if key == 'g' => self.vi_motion('g', n, op),
                'r' if self.at < self.line_end() => {
                    self.vi_save();
                    let len = self.text[self.at..self.line_end()].chars().take(n).count();
                    let end =
                        self.text[self.at..].char_indices().nth(len).map_or(self.text.len(), |(i, _)| self.at + i);
                    self.remove(self.at..end);
                    self.insert(&key.to_string().repeat(len));
                    self.at = self.prev_char();
                }
                'i' | 'a' if matches!(key, 'w' | 'W') => {
                    let big = key == 'W';
                    let mut start = self.at;
                    let kind = self.text[start..].chars().next().map(|c| class(c, big));
                    while start > self.line_start()
                        && self.text[..start].chars().next_back().map(|c| class(c, big)) == kind
                    {
                        start = prev(&self.text, start);
                    }
                    let mut end = start;
                    for _ in 0..n {
                        end = word(&self.text, end, key);
                    }
                    if waiting == 'i' {
                        end = start + self.text[start..end].trim_end().len();
                    }
                    self.vi_apply(op.unwrap(), start..end, false);
                }
                _ => {}
            }
        } else if key.is_ascii_digit() && (key != '0' || self.vim.count != 0) {
            self.vim.count = (self.vim.count * 10 + key.to_digit(10).unwrap() as usize).min(100_000);
            return;
        } else if matches!(key, '"' | 'g' | 'r') || op.is_some() && matches!(key, 'i' | 'a') {
            self.vim.waiting = Some(key);
            return;
        } else if let Some(action) = op {
            if key == action {
                let lines = self.vi_lines(n);
                self.vi_apply(action, lines, true);
            } else {
                self.vi_motion(key, n, op);
            }
        } else {
            match key {
                'i' | 'I' | 'a' | 'A' | 'O' | 'o' => self.vi_insert(key),
                'c' | 'd' | 'y' => {
                    self.vim.operator = Some((key, n));
                    self.vim.count = 0;
                    return;
                }
                'p' | 'P' => self.vi_paste(key == 'p', n),
                'C' | 'D' => self.vi_apply(if key == 'C' { 'c' } else { 'd' }, self.at..self.line_end(), false),
                'S' | 'Y' => {
                    let lines = self.vi_lines(n);
                    self.vi_apply(if key == 'S' { 'c' } else { 'y' }, lines, true);
                }
                's' | 'x' | 'X' => {
                    let first = self.at;
                    self.vi_motion(if key == 'X' { 'h' } else { 'l' }, n, None);
                    let end = self.at;
                    self.at = first;
                    self.vi_apply(if key == 's' { 'c' } else { 'd' }, first.min(end)..first.max(end), false);
                }
                'u' | 'U' => {
                    for _ in 0..n {
                        let old = if key == 'u' { self.vim.undo.pop_back() } else { self.vim.redo.pop() };
                        let Some((text, at)) = old else { break };
                        let current = (std::mem::replace(&mut self.text, text), self.at);
                        self.at = at;
                        self.text_rev = self.text_rev.wrapping_add(1);
                        if key == 'u' {
                            self.vim.redo.push(current);
                        } else {
                            self.vim.undo.push_back(current);
                        }
                    }
                }
                _ => self.vi_motion(key, n, None),
            }
        }
        self.vim.reset();
    }

    pub(super) fn vi_handle(&mut self, key: &Key) -> bool {
        if !self.vim.on || self.find.is_some() {
            return false;
        }
        if !self.vim.normal {
            if *key != Key::Esc {
                return false;
            }
            self.vim.normal = true;
            self.last_esc = None;
            self.menu_closed = true;
            if self.at > self.line_start() {
                self.at = self.prev_char();
            }
            return true;
        }
        let c = match key {
            Key::Char(c) => *c,
            Key::Left | Key::Backspace => 'h',
            Key::Right => 'l',
            Key::Up => 'k',
            Key::Down => 'j',
            Key::Home => '0',
            Key::End => '$',
            Key::Delete => 'x',
            _ => {
                self.vim.reset();
                return false;
            }
        };
        self.flash = None;
        self.vi_key(c);
        if self.vim.normal {
            self.normal_cursor();
        }
        self.menu_at = 0;
        self.refresh_files();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    fn feed(input: &mut Input, keys: &str) {
        for c in keys.chars() {
            input.handle(if c == '\x1b' { Key::Esc } else { Key::Char(c) }, Instant::now());
            assert!(input.text.is_char_boundary(input.at));
        }
    }
    #[test]
    fn normal_mode_edits_are_unicode_safe_and_keep_whole_pastes_in_named_registers() {
        for named in ["", "\"a"] {
            let mut input = Input::new(vec![]);
            input.set_vim(true);
            let (first, other) = ("[Pasted text #1 +30 lines]", "[Image #2]");
            input.put(&format!("{first} {other}"));
            feed(&mut input, &format!("\x1b0{named}dw"));
            assert_eq!(input.text, format!(" {other}"));
            feed(&mut input, &format!("{named}p"));
            assert_eq!(input.text, format!(" {first}{other}"));
            input.put("好 hello there");
            feed(&mut input, "02wciw世界\x1b");
            assert_eq!(input.text, "好 hello 世界");
            feed(&mut input, "u");
            assert_eq!(input.text, "好 hello there");
        }
    }

    #[test]
    fn a_single_escape_goes_to_normal_mode_before_stopping_a_live_turn() {
        let mut input = Input::new(vec![]);
        input.set_vim(true);
        input.busy = true;
        feed(&mut input, "hello world\x1b0xxA!\x1b");
        assert_eq!(input.text, "llo world!");
        assert!(input.vim.normal);
        assert_eq!(input.handle(Key::Esc, Instant::now()), super::super::Outcome::Stop);
    }

    #[test]
    fn every_motion_keeps_a_cursor_on_a_character_boundary() {
        use rand::{Rng, SeedableRng};
        let mut rng = rand::rngs::StdRng::seed_from_u64(33);
        let mut editor = Input::new(vec![]);
        editor.set_vim(true);
        let keys = b"0Gg^$iIwWebBcdylhjkoOUuAapsSPXxYrd123";
        for _ in 0..120 {
            editor.vim.submitted();
            editor.put("éa\n\n🌍 汉字 [Image #1]\nmore\n");
            feed(&mut editor, "\x1b");
            for _ in 0..42 {
                let c = if editor.vim.normal { keys[rng.gen_range(0..keys.len())] as char } else { '\x1b' };
                feed(&mut editor, &c.to_string());
                if editor.text.len() > 4096 {
                    editor.vim.submitted();
                    editor.put("more 🌍");
                }
            }
        }
    }
}
