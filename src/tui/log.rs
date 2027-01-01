//! Conversation pane. Keep a print's source so that a new width can lay it out again. Ordinary frames only
//! visit the visible rows. The worker appends prints while the input thread scrolls and searches them.

use super::{paint, shown_cow};
use crate::render::clean;
use crate::rich::{cell_len, char_cells};
use crate::util::clean_cow;
use regex::Regex;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

pub(crate) type Layout = Box<dyn Fn(usize, bool) -> String + Send>;

enum Source {
    Fixed(String),
    Layout(Layout),
}

struct Block {
    start: usize,
    user: bool,
    expandable: bool,
    ends_nl: bool,
    source: Source,
}

struct LiveOutput {
    index: usize,
    path: String,
    checked: Instant,
    size: u64,
}

#[derive(Default)]
struct Log {
    lines: Vec<String>,
    blocks: Vec<Block>,
    version: u64,
    width: usize,
    height: usize,
    top: usize,
    offset: usize,
    expanded: bool,
    output: Option<LiveOutput>,
    palette: &'static str,
    query: String,
    found: Option<Pos>,
    search_cache: Option<(u64, String, Vec<Pos>, Vec<usize>)>,
    plain_cache: Option<(u64, Vec<String>)>,
    view_cache: Option<(u64, usize, usize, Arc<Vec<String>>)>,
    selection: Option<Selection>,
    pressed: Option<(Instant, Pos)>,
}

impl Log {
    fn bump(&mut self) {
        self.version = self.version.wrapping_add(1);
        self.view_cache = None;
    }

    fn count(&self) -> usize {
        self.lines.len() - usize::from(self.lines.last().is_some_and(String::is_empty))
    }

    fn append_lines(lines: &mut Vec<String>, text: &str) {
        let text = super::color::log(text);
        let mut parts = text.split('\n');
        if let (Some(first), Some(last)) = (parts.next(), lines.last_mut()) {
            last.push_str(first);
        }
        lines.extend(parts.map(str::to_string));
    }

    fn append(&mut self, text: &str) {
        Self::append_lines(&mut self.lines, text);
        self.bump();
    }

    fn push(&mut self, user: bool, expandable: bool, source: Source) -> usize {
        let before = self.count();
        let index = self.blocks.len();
        let start = self.lines.len() - 1;
        let ends_nl = match &source {
            Source::Fixed(text) => {
                let nl = text.is_empty() || text.ends_with('\n');
                self.append(text);
                nl
            }
            Source::Layout(draw) => {
                let text = draw(self.width, self.expanded);
                let nl = text.is_empty() || text.ends_with('\n');
                self.append(&text);
                nl
            }
        };
        if self.offset > 0 {
            self.offset += self.count() - before;
        }
        self.blocks.push(Block { start, user, expandable, ends_nl, source });
        index
    }

    /// Re-render a single block and splice its lines without re-executing subsequent layout closures.
    fn update_block(&mut self, index: usize) {
        let Some(block) = self.blocks.get(index) else { return };
        let start = block.start;
        let was_nl = block.ends_nl;
        // If an earlier block lacks a trailing newline, this block starts mid-line; rebuild from the earliest such one.
        let mut from = index;
        while from > 0 && !self.blocks[from - 1].ends_nl {
            from -= 1;
        }
        if from < index {
            self.redraw(from, self.blocks[from].start);
            return;
        }
        let old_end = self.blocks.get(index + 1).map_or(self.lines.len().saturating_sub(1), |b| b.start);
        let rendered = match &block.source {
            Source::Fixed(text) => text.clone(),
            Source::Layout(draw) => draw(self.width, self.expanded),
        };
        let now_nl = rendered.is_empty() || rendered.ends_with('\n');
        if !was_nl || !now_nl {
            self.redraw(index, start);
            return;
        }
        let before = self.count();
        let mut repl = vec![String::new()];
        Self::append_lines(&mut repl, &rendered);
        if repl.last().is_some_and(String::is_empty) {
            repl.pop();
        }
        let new_len = repl.len();
        let old_len = old_end.saturating_sub(start);
        self.lines.splice(start..old_end, repl);
        let delta = new_len as isize - old_len as isize;
        if delta != 0 {
            for b in &mut self.blocks[index + 1..] {
                b.start = b.start.saturating_add_signed(delta);
            }
        }
        self.blocks[index].ends_nl = now_nl;
        self.bump();
        if self.offset > 0 {
            self.offset = (self.offset + self.count()).saturating_sub(before);
        }
    }

    fn show(&mut self, line: usize, row: usize) {
        self.offset = self.count().saturating_add(row).saturating_sub(line + self.height);
    }

    /// Replace a suffix atomically. Use the print and the row within it as the anchor on resize. The number of
    /// lines before it can change by thousands when the terminal becomes narrower.
    fn redraw(&mut self, from: usize, start: usize) {
        let before = self.count();
        let anchor = (self.offset != 0 && !self.blocks.is_empty()).then(|| {
            let i = self.blocks.partition_point(|b| b.start <= self.top).saturating_sub(1);
            (i, self.top.saturating_sub(self.blocks[i].start))
        });
        self.lines.truncate(start);
        self.lines.push(String::new());
        for i in from..self.blocks.len() {
            self.blocks[i].start = self.lines.len() - 1;
            let ends_nl = match &self.blocks[i].source {
                Source::Fixed(text) => {
                    let nl = text.is_empty() || text.ends_with('\n');
                    Self::append_lines(&mut self.lines, text);
                    nl
                }
                Source::Layout(draw) => {
                    let text = draw(self.width, self.expanded);
                    let nl = text.is_empty() || text.ends_with('\n');
                    Self::append_lines(&mut self.lines, &text);
                    nl
                }
            };
            self.blocks[i].ends_nl = ends_nl;
        }
        self.bump();
        if let Some((i, within)) = anchor.filter(|(i, _)| *i >= from) {
            let end = self.blocks.get(i + 1).map_or(self.count(), |b| b.start);
            let line = self.blocks[i].start;
            self.show((line + within).min(end.saturating_sub(1).max(line)), 0);
        } else if self.offset > 0 {
            self.offset = (self.offset + self.count()).saturating_sub(before);
        }
    }
}

pub struct ScreenLog(Mutex<Log>);

// Distinguish links made by our Markdown renderer from terminal escapes in a command's output.
static LINK: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| format!("\x1b]8;id={};", uuid::Uuid::new_v4().simple()));

impl Default for ScreenLog {
    fn default() -> Self {
        Self(Mutex::new(Log { lines: vec![String::new()], width: 80, ..Log::default() }))
    }
}

impl ScreenLog {
    fn lock(&self) -> MutexGuard<'_, Log> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn clear(&self) {
        let mut log = self.lock();
        let next_ver = log.version.wrapping_add(1);
        *log = Log {
            version: next_ver,
            width: log.width,
            height: log.height,
            expanded: log.expanded,
            lines: vec![String::new()],
            ..Log::default()
        };
    }

    pub fn write(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut log = self.lock();
        // A writer can split a line (even one UTF-8 character) across several writes.
        if let Some(Block { source: Source::Fixed(raw), ends_nl, .. }) = log.blocks.last_mut() {
            raw.push_str(text);
            *ends_nl = raw.is_empty() || raw.ends_with('\n');
            let before = log.count();
            log.append(text);
            if log.offset > 0 {
                log.offset += log.count() - before;
            }
        } else {
            log.push(false, false, Source::Fixed(text.into()));
        }
    }

    pub(crate) fn print(&self, user: bool, draw: Layout) -> usize {
        self.lock().push(user, false, Source::Layout(draw))
    }

    pub(crate) fn print_expandable(&self, user: bool, draw: Layout) -> usize {
        self.lock().push(user, true, Source::Layout(draw))
    }

    pub fn lines(&self) -> Vec<String> {
        self.lock().lines.clone()
    }

    pub fn scrollback(&self, keep: usize) -> String {
        super::scrollback(&self.lock().lines, keep)
    }

    pub(super) fn version(&self) -> u64 {
        self.lock().version
    }

    pub(crate) fn mark(&self) -> usize {
        self.lock().blocks.len()
    }

    /// Only take back prints belonging to the failed response. Commands typed during the stream stay put.
    pub(crate) fn discard(&self, prints: &mut Vec<std::ops::Range<usize>>) {
        let mut log = self.lock();
        let Some(first) = prints.first().map(|p| p.start) else { return };
        let start = log.blocks[first].start;
        for range in prints.drain(..).rev() {
            log.blocks.drain(range);
        }
        log.selection = None;
        log.redraw(first, start);
    }

    pub(crate) fn update(&self, index: usize) {
        self.lock().update_block(index);
    }

    pub(crate) fn follow(&self, index: usize, path: Option<String>) {
        self.lock().output = path.map(|path| LiveOutput { index, path, checked: Instant::now(), size: 0 });
    }

    pub(crate) fn expanded(&self) -> bool {
        self.lock().expanded
    }

    pub(crate) fn flip_expanded(&self) -> bool {
        let mut log = self.lock();
        log.expanded = !log.expanded;
        log.expanded
    }

    pub fn toggle_commands(&self) -> bool {
        let mut log = self.lock();
        log.expanded = !log.expanded;
        log.offset = 0;
        log.selection = None;
        let expandable_count = log.blocks.iter().filter(|b| b.expandable).count();
        if expandable_count == 0 {
            return log.expanded;
        }
        let n_blocks = log.blocks.len();
        if log.blocks.iter().take(n_blocks.saturating_sub(1)).any(|b| !b.ends_nl) {
            log.redraw(0, 0);
            return log.expanded;
        }
        if expandable_count == 1 {
            if let Some(idx) = log.blocks.iter().position(|b| b.expandable) {
                log.update_block(idx);
            }
            return log.expanded;
        }
        // Single O(n) forward rebuild when multiple command blocks change, reusing unchanged blocks' rendered lines.
        let old_starts: Vec<usize> = log.blocks.iter().map(|b| b.start).collect();
        let cap = log.lines.len();
        let mut old_lines = std::mem::replace(&mut log.lines, Vec::with_capacity(cap));
        let old_total = old_lines.len();
        let mut new_lines = vec![String::new()];
        let width = log.width;
        let expanded = log.expanded;
        let mut fallback_from: Option<usize> = None;
        for i in 0..n_blocks {
            let old_start = old_starts[i];
            let old_end = old_starts.get(i + 1).copied().unwrap_or(old_total.saturating_sub(1));
            let next_start = new_lines.len() - 1;
            log.blocks[i].start = next_start;
            if !log.blocks[i].expandable {
                // Previous expandable block may have omitted its trailing '\n'; fall back to redraw if so.
                if !new_lines.last().is_some_and(String::is_empty) {
                    fallback_from = Some(i);
                    break;
                }
                if i + 1 == n_blocks && !log.blocks[i].ends_nl {
                    // Preserve both complete lines and the unterminated final partial line.
                    new_lines.pop();
                    for line in &mut old_lines[old_start..old_total] {
                        new_lines.push(std::mem::take(line));
                    }
                } else if old_end > old_start {
                    let tail = new_lines.pop().unwrap_or_default();
                    for line in &mut old_lines[old_start..old_end] {
                        new_lines.push(std::mem::take(line));
                    }
                    new_lines.push(tail);
                }
            } else {
                let text = match &log.blocks[i].source {
                    Source::Fixed(text) => text.clone(),
                    Source::Layout(draw) => draw(width, expanded),
                };
                log.blocks[i].ends_nl = text.is_empty() || text.ends_with('\n');
                Log::append_lines(&mut new_lines, &text);
            }
        }
        log.lines = new_lines;
        if let Some(from) = fallback_from {
            let start = log.blocks[from].start;
            log.redraw(from, start);
        } else {
            log.bump();
        }
        log.expanded
    }

    pub fn reflow(&self, width: usize) {
        let mut log = self.lock();
        let palette = crate::theme::current().text;
        if log.width != width || log.palette != palette {
            log.palette = palette;
            if log.width != width {
                log.width = width.max(1);
                log.selection = None;
                log.pressed = None;
            }
            log.redraw(0, 0);
        } else if log.expanded {
            // Modal pickers reflow the same log. Keep the expanded block current there too.
            let Some(output) = log.output.as_mut() else { return };
            if output.checked.elapsed() < Duration::from_millis(500) {
                return;
            }
            output.checked = Instant::now();
            let size = std::fs::metadata(&output.path).map(|m| m.len()).unwrap_or_default();
            if size != output.size {
                output.size = size;
                let index = output.index;
                log.update_block(index);
            }
        }
    }

    pub fn scroll(&self, delta: isize) {
        let mut log = self.lock();
        log.offset = log.offset.saturating_add_signed(delta).min(log.count().saturating_sub(log.height));
    }

    pub fn page(&self, up: bool) {
        let rows = self.lock().height.saturating_sub(2).max(1) as isize;
        self.scroll(if up { rows } else { -rows });
    }

    pub fn bottom(&self) -> bool {
        std::mem::take(&mut self.lock().offset) != 0
    }

    pub fn to_message(&self, earlier: bool) -> bool {
        let mut log = self.lock();
        let mut marks = log.blocks.iter().filter(|b| b.user).map(|b| b.start);
        let line = if earlier { marks.rfind(|&n| n < log.top) } else { marks.find(|&n| n > log.top) };
        if let Some(n) = line {
            log.show(n, 0);
            true
        } else {
            !earlier && std::mem::take(&mut log.offset) != 0
        }
    }

    pub(super) fn view_shared(&self, height: usize) -> (u64, usize, Arc<Vec<String>>) {
        let mut log = self.lock();
        log.height = height;
        let count = log.count();
        log.offset = log.offset.min(count.saturating_sub(height));
        let end = count - log.offset;
        log.top = end.saturating_sub(height);
        if let Some((ver, h, off, ref cached)) = log.view_cache {
            if ver == log.version && h == height && off == log.offset {
                return (ver, off, Arc::clone(cached));
            }
        }
        let search_styles = (!log.query.is_empty()).then(|| {
            (
                format!("\x1b[{}m", crate::theme::sgr("search.current").unwrap()),
                format!("\x1b[{}m", crate::theme::sgr("search").unwrap()),
            )
        });
        let styles = search_styles.as_ref().map(|(c, m)| (c.as_str(), m.as_str()));
        let mut rows: Vec<_> = (log.top..end).map(|n| log.decorate(n, styles)).collect();
        if log.offset > 0 {
            if let Some(row) = rows.last_mut() {
                *row = paint("2", &format!("  ↓ {} newer lines · scroll down, PgDn or End", log.offset));
            }
        }
        let rows = Arc::new(rows);
        log.view_cache = Some((log.version, height, log.offset, Arc::clone(&rows)));
        (log.version, log.offset, rows)
    }

    pub fn view(&self, height: usize) -> Vec<String> {
        (*self.view_shared(height).2).clone()
    }
}

type Pos = (usize, usize);

#[derive(Default)]
struct Selection {
    from: Pos,
    to: Pos,
    word: bool,
}

impl Selection {
    fn bounds(&self) -> Option<(Pos, Pos)> {
        if self.from == self.to && !self.word {
            return None;
        }
        let end = self.from.max(self.to);
        Some((self.from.min(self.to), (end.0, end.1 + 1)))
    }
}

struct Row {
    text: String,
    start: usize,
    end: usize,
    join: Option<&'static str>,
}

impl Row {
    /// Work in cells, not bytes. Older output without a copy mark can still have a thread beside it.
    fn read(line: &str) -> Self {
        static GUTTER: OnceLock<Regex> = OnceLock::new();
        let gutter = GUTTER.get_or_init(|| Regex::new(r"^ (?:[├╰]─ |│ {0,2}|› )").unwrap());
        let raw = clean(line.rsplit('\r').next().unwrap_or(line));
        let join = match raw.trim_end().chars().next_back() {
            Some('\u{2063}') => Some(" "),
            Some('\u{2062}') => Some(""),
            _ => None,
        };
        let text = super::strip_marks(&raw);
        let start = match raw.rsplit_once('\u{2064}') {
            Some((prefix, _)) => cell_len(&super::strip_marks(prefix)),
            None => gutter.find(&text).map_or(0, |m| cell_len(m.as_str())),
        };
        let end = cell_len(text.trim_end());
        Row { text, start, end, join }
    }

    fn range(&self, n: usize, (first, last): (Pos, Pos)) -> (usize, usize) {
        let start = if n == first.0 { first.1.max(self.start) } else { self.start };
        let end = if n == last.0 { last.1.min(self.end) } else { self.end };
        (start, end)
    }
}

fn cells(text: &str, start: usize, end: usize) -> String {
    let mut col: usize = 0;
    text.chars()
        .filter(|&ch| {
            let w = char_cells(ch);
            let at = if w == 0 { col.saturating_sub(1) } else { col };
            col += w;
            (start..end).contains(&at)
        })
        .collect()
}

fn contains_ascii_icase(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.len() < needle_lower.len() {
        return false;
    }
    let first = needle_lower[0];
    let first_upper = first.to_ascii_uppercase();
    let end = haystack.len() - needle_lower.len();
    let mut i = 0;
    while i <= end {
        let b = haystack[i];
        if (b == first || b == first_upper) && haystack[i..i + needle_lower.len()].eq_ignore_ascii_case(needle_lower) {
            return true;
        }
        i += 1;
    }
    false
}

fn hits(text: &str, query: &str) -> Vec<(usize, usize)> {
    if query.is_ascii() && !contains_ascii_icase(text.as_bytes(), query.as_bytes()) {
        return vec![];
    }
    let lower = text.to_lowercase();
    let mut last = 0;
    let mut col: usize = 0;
    let width = cell_len(query);
    lower
        .match_indices(query)
        .map(|(i, word)| {
            let start = col + cell_len(&lower[last..i]);
            last = i + word.len();
            col = start + width;
            (start, col)
        })
        .collect()
}

/// Preserve the original ANSI runs. Highlight only their visible characters, even across a colour reset.
fn highlight(line: &str, ranges: &[(usize, usize, &str)]) -> String {
    if ranges.is_empty() {
        return line.into();
    }
    let mut out = String::new();
    let mut col: usize = 0;
    let mut ansi = false;
    let mut active = "";
    let mut original = String::new();
    for c in line.chars() {
        if c == '\x1b' || ansi {
            if !ansi {
                original.clear();
            }
            ansi = c != 'm';
            original.push(c);
            out.push(c);
            active = "";
            continue;
        }
        let width = char_cells(c);
        let at = if width > 0 { col } else { col.saturating_sub(1) };
        let code = ranges.iter().rev().find(|&&(a, b, _)| a <= at && at < b).map_or("", |r| r.2);
        if code != active {
            if !active.is_empty() {
                out.push_str("\x1b[0m");
                out.push_str(&original);
            }
            out.push_str(code);
            active = code;
        }
        out.push(c);
        col += width;
    }
    if !active.is_empty() {
        out.push_str("\x1b[0m");
    }
    out
}

impl Log {
    fn decorate(&self, n: usize, search_styles: Option<(&str, &str)>) -> String {
        let text = shown_cow(&self.lines[n]);
        let mut ranges = vec![];
        if let Some((current, matched)) = search_styles {
            let plain = clean_cow(&text);
            for (a, b) in hits(&plain, &self.query) {
                let style = if self.found == Some((n, a)) { current } else { matched };
                ranges.push((a, b, style));
            }
        }
        if let Some(sel) = self.selection.as_ref().and_then(Selection::bounds) {
            let ((first, _), (last, _)) = sel;
            if (first..=last).contains(&n) {
                let (a, b) = Row::read(&self.lines[n]).range(n, sel);
                ranges.push((a, b, "\x1b[7m"));
            }
        }
        if ranges.is_empty() {
            text.into_owned()
        } else {
            highlight(&text, &ranges)
        }
    }

    fn selected(&self) -> String {
        static LEAD: OnceLock<Regex> = OnceLock::new();
        let lead = LEAD.get_or_init(|| Regex::new(r"^\s*[^\w\s]*\s*").unwrap());
        let Some(sel) = self.selection.as_ref().and_then(Selection::bounds) else { return String::new() };
        let mut out: Vec<String> = vec![];
        let mut join = None;
        let mut prefix = String::new();
        let ((first, _), (last, _)) = sel;
        let end = self.count().min(last + 1);
        for (n, line) in self.lines.iter().enumerate().take(end).skip(first) {
            let row = Row::read(line);
            let (a, b) = row.range(n, sel);
            let piece = cells(&row.text, a, b);
            let text = piece.trim_end();
            if let (Some(glue), Some(last)) = (join, out.last_mut()) {
                let part = if prefix.trim().is_empty() { text } else { text.strip_prefix(&prefix).unwrap_or(text) };
                if !last.is_empty() {
                    last.push_str(glue);
                }
                last.push_str(part.trim_start());
            } else {
                prefix = lead.find(text).map_or("", |m| m.as_str()).into();
                out.push(text.into());
            }
            join = row.join;
        }
        if out.len() > 1 {
            let indent = out
                .iter()
                .filter(|s| !s.is_empty())
                .map(|s| s.len() - s.trim_start_matches(' ').len())
                .min()
                .unwrap_or(0);
            for s in out.iter_mut().filter(|s| !s.is_empty()) {
                s.drain(..indent);
            }
        }
        out.join("\n")
    }
}

impl ScreenLog {
    pub fn search(&self, query: &str, step: i32) -> (usize, usize) {
        let mut log = self.lock();
        let lower = query.to_lowercase();
        log.query = lower.clone();
        log.view_cache = None;
        if lower.is_empty() {
            log.found = None;
            log.search_cache = None;
            return (0, 0);
        }
        let cache_hit = log.search_cache.as_ref().is_some_and(|(v, q, _, _)| *v == log.version && *q == lower);
        if !cache_hit {
            let ver = log.version;
            if log.plain_cache.as_ref().is_none_or(|(v, _)| *v != ver) {
                let plain: Vec<String> = log
                    .lines
                    .iter()
                    .map(|line| {
                        let vis = shown_cow(line);
                        clean_cow(&vis).into_owned()
                    })
                    .collect();
                log.plain_cache = Some((ver, plain));
            }
            let prev_lines = log
                .search_cache
                .as_ref()
                .filter(|(v, q, _, _)| *v == ver && !q.is_empty() && lower.starts_with(q.as_str()))
                .map(|(_, _, _, lines)| lines.clone());
            let plain = &log.plain_cache.as_ref().unwrap().1;
            let mut all = Vec::new();
            let mut matched_lines = Vec::new();
            if let Some(candidates) = prev_lines {
                for n in candidates {
                    if let Some(text) = plain.get(n) {
                        let found = hits(text, &lower);
                        if !found.is_empty() {
                            matched_lines.push(n);
                            all.extend(found.into_iter().map(|(a, _)| (n, a)));
                        }
                    }
                }
            } else {
                for (n, text) in plain.iter().enumerate() {
                    let found = hits(text, &lower);
                    if !found.is_empty() {
                        matched_lines.push(n);
                        all.extend(found.into_iter().map(|(a, _)| (n, a)));
                    }
                }
            }
            log.search_cache = Some((ver, lower, all, matched_lines));
        }
        let all = &log.search_cache.as_ref().unwrap().2;
        if all.is_empty() {
            log.found = None;
            return (0, 0);
        }
        let here = log.found.unwrap_or((log.count(), 0));
        let i = if step > 0 {
            all.partition_point(|&at| at <= here) % all.len()
        } else {
            let pos = all.partition_point(|&at| at < here || step == 0 && at == here);
            pos.checked_sub(1).unwrap_or(all.len() - 1)
        };
        let found = all[i];
        let total = all.len();
        log.found = Some(found);
        let row = (log.height / 2).saturating_sub(1);
        log.show(found.0, row);
        (i + 1, total)
    }

    pub fn end_search(&self) {
        let mut log = self.lock();
        log.query.clear();
        log.found = None;
        log.view_cache = None;
    }

    pub fn press(&self, row: usize, col: usize, now: Instant) {
        static WORD: OnceLock<Regex> = OnceLock::new();
        let mut log = self.lock();
        log.view_cache = None;
        let n = log.top + row;
        if row >= log.height || n >= log.count() {
            log.selection = None;
            return;
        }
        let at = (n, col);
        let previous = log.pressed.replace((now, at));
        let mut sel = Selection { from: at, to: at, word: false };
        if previous.is_some_and(|(time, p)| p == at && now.duration_since(time) < Duration::from_millis(400)) {
            let word = WORD.get_or_init(|| Regex::new(r"[\w./~:@%+=-]+").unwrap());
            let text = Row::read(&log.lines[n]).text;
            for m in word.find_iter(&text) {
                let start = cell_len(&text[..m.start()]);
                let end = start + cell_len(m.as_str());
                if (start..end).contains(&col) {
                    sel = Selection { from: (n, start), to: (n, end - 1), word: true };
                    break;
                }
            }
        }
        log.selection = Some(sel);
    }

    pub fn drag(&self, row: usize, col: usize) {
        let mut log = self.lock();
        if log.selection.is_none() {
            return;
        }
        let last = log.height.saturating_sub(1);
        let old_offset = log.offset;
        if row == 0 && log.top > 0 {
            log.offset += 1;
        } else if row >= last {
            log.offset = log.offset.saturating_sub(1);
        }
        let to = (log.top + row.min(last), col);
        let mut changed = log.offset != old_offset;
        if let Some(sel) = &mut log.selection {
            if sel.to != to || sel.word {
                sel.to = to;
                sel.word = false;
                changed = true;
            }
        }
        if changed {
            log.view_cache = None;
        }
    }

    pub(crate) fn link_start(out: &mut String, url: &str) {
        out.push_str(&LINK);
        out.push_str(url);
        out.push_str("\x1b\\");
    }

    pub(super) fn clicked_link(&self, row: usize, col: usize) -> Option<String> {
        let log = self.lock();
        let n = log.top + row;
        let selection = log.selection.as_ref()?;
        if row >= log.height || selection.word || selection.from != (n, col) || selection.to != (n, col) {
            return None;
        }
        let mut line = log.lines.get(n)?.rsplit('\r').next()?;
        let mut start = 0;
        while let Some((prefix, rest)) = line.split_once(LINK.as_str()) {
            start += cell_len(&super::strip_marks(&clean(prefix)));
            let (url, body) = rest.split_once("\x1b\\")?;
            let (text, rest) = body.split_once("\x1b]8;;\x1b\\")?;
            let end = start + cell_len(&clean(text));
            if (start..end).contains(&col) && crate::markdown::web_link(url) {
                return Some(url.to_owned());
            }
            start = end;
            line = rest;
        }
        None
    }

    pub fn release(&self) -> String {
        let mut log = self.lock();
        let text = log.selected();
        if text.is_empty() {
            log.selection = None;
            log.view_cache = None;
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paging_leaves_two_lines_of_overlap_and_new_output_keeps_the_view() {
        let log = ScreenLog::default();
        log.write("0\n1\n2\n3\n4\n5\n6\n7\n8\n9\n");
        assert_eq!(log.view(5), ["5", "6", "7", "8", "9"]);
        log.page(true);
        let rows = log.view(5);
        assert_eq!(rows[..4], ["2", "3", "4", "5"]);
        assert!(rows[4].contains("3 newer lines"));
        log.write("ten\neleven\n");
        assert_eq!(log.view(5)[..4], rows[..4]);
        log.scroll(200);
        assert_eq!(log.view(5)[0], "0");
        log.page(false);
        assert_eq!(log.view(5)[0], "3");
        assert!(log.bottom());
        assert!(!log.bottom());
        assert_eq!(log.view(2), ["ten", "eleven"]);
    }

    #[test]
    fn width_changes_keep_the_same_print_in_view_and_recompute_the_message_marks() {
        let log = ScreenLog::default();
        for i in 0..4 {
            log.print(true, Box::new(move |w, _| format!("m{i}\n{}", "more\n".repeat(100 / w))));
        }
        assert_eq!(log.view(3)[0], "more");
        assert!(log.to_message(true));
        assert_eq!(log.view(3)[0], "m2");
        log.reflow(20);
        assert_eq!(log.view(3)[0], "m2");
        assert!(log.to_message(true));
        assert_eq!(log.view(3)[0], "m1");
        assert!(log.to_message(false));
        assert_eq!(log.view(3)[0], "m2");
        log.scroll(2);
        assert_eq!(log.view(3)[0], "more");
        log.reflow(80);
        assert_eq!(log.view(3)[0], "more");
        log.bottom();
        assert!(!log.view(1)[0].contains("newer"));
        assert!(log.view(0).is_empty());
    }
}

#[cfg(test)]
mod rendering {
    use super::*;
    use crate::render::Renderer;
    use std::sync::Arc;

    #[test]
    fn reflow_rebuilds_markdown_and_user_rows_from_the_original_text() {
        let log = Arc::new(ScreenLog::default());
        let mut r = Renderer::screen(log.clone());
        r.user("one two three four five six seven", &[]);
        r.reply("Something **bold** in a reply long enough to rewrap with 你好 and a list.\n\n- yes\n- no");
        let original = log.lines();
        log.reflow(19);
        let narrow = log.lines();
        assert!(narrow.len() > original.len());
        for row in log.view(50) {
            assert!(!row.contains(['\u{2062}', '\u{2063}', '\u{2064}']));
        }
        log.reflow(80);
        assert_eq!(log.lines(), original);
        assert!(!crate::tui::scrollback(&log.lines(), 100).contains(['\u{2062}', '\u{2063}', '\u{2064}']));
    }
}

#[cfg(test)]
mod navigation {
    use super::*;
    use std::time::Instant;

    #[test]
    fn search_starts_at_the_end_cycles_both_ways_and_keeps_the_last_view() {
        let log = ScreenLog::default();
        log.write("你one\nfirst\nmiddle\nlast\nONE plus one\nmore\n");
        log.view(3);
        assert_eq!(log.search("one", 0), (3, 3));
        assert_eq!(log.search("one", -1), (2, 3));
        assert_eq!(log.search("One", 0), (2, 3));
        assert_eq!(log.search("one", -1), (1, 3));
        assert_eq!(log.lock().found, Some((0, 2)));
        assert!(log.view(3)[0].contains("\x1b["));
        assert_eq!(log.search("one", -1), (3, 3));
        assert_eq!(log.search("one", 1), (1, 3));
        log.end_search();
        assert_eq!(log.view(3)[0], "你one");
        assert_eq!(log.search("absent", 0), (0, 0));
    }

    #[test]
    fn copy_joins_soft_wraps_but_keeps_explicit_newlines_and_omits_the_thread() {
        use crate::render::Renderer;
        use std::sync::Arc;
        let log = Arc::new(ScreenLog::default());
        log.reflow(19);
        let mut r = Renderer::screen(log.clone());
        let text = "alpha 界面 hello extraordinarilylongword after\n  indented text";
        r.user(text, &[]);
        let rows = log.view(20);
        assert!(rows.len() > 2);
        log.press(rows.len() - 1, 18, Instant::now());
        log.drag(0, 0);
        log.lock().palette = "other";
        log.reflow(19);
        assert_eq!(log.release(), text);
        assert!(log.view(20)[0].contains("\x1b[7m"));
        log.reflow(22);
        assert!(log.release().is_empty());
    }

    #[test]
    fn clicking_a_wrapped_web_link_uses_cells_and_ignores_escapes_from_commands() {
        let log = ScreenLog::default();
        let now = Instant::now();
        let lines = crate::markdown::render("語 [two words](https://x.dev/a)", 12);
        log.write(&crate::render::Renderer::draw_lines(&lines, Some(crate::rich::ColorSystem::TrueColor)));
        log.write("\x1b]8;;https://other.example\x1b\\text\x1b]8;;\x1b\\\n");
        let rows = log.view(10);
        for (row, text) in rows.iter().enumerate() {
            let text = clean(text);
            assert!(!text.contains("id="));
            for word in ["two", "words", "x.dev", "text", "語"] {
                if let Some(i) = text.find(word) {
                    let col = cell_len(&text[..i]);
                    log.press(row, col, now);
                    let link = log.clicked_link(row, col);
                    assert_eq!(link.as_deref(), (!matches!(word, "text" | "語")).then_some("https://x.dev/a"));
                    log.drag(row, col + 1);
                    assert!(log.clicked_link(row, col + 1).is_none());
                    log.release();
                }
            }
        }
        for url in ["file:///tmp/f", "mailto:a@b", "-a Calculator", "https://x.dev/a b", "https://x.dev/\x1b"] {
            assert!(!crate::markdown::web_link(url));
        }
    }

    #[test]
    fn double_click_copies_a_path_and_a_single_click_copies_nothing() {
        let log = ScreenLog::default();
        log.write(" ├─ look at \x1b[1m~/folder/abc.rs:22\x1b[0m here\n");
        log.view(5);
        let now = Instant::now();
        log.press(0, 13, now);
        assert_eq!(log.release(), "");
        log.press(0, 13, now);
        assert_eq!(log.release(), "~/folder/abc.rs:22");
        log.press(0, 99, now);
        assert_eq!(log.release(), "");
    }

    #[test]
    fn toggle_commands_rebuilds_many_interleaved_blocks_identically_to_full_redraw() {
        let log = ScreenLog::default();
        for i in 0..40 {
            log.print(false, Box::new(move |_, _| format!("prose block {i}\nsecond line {i}\n")));
            log.print_expandable(
                false,
                Box::new(
                    move |_, expanded| {
                        if expanded {
                            format!("cmd {i}\n  out-a\n  out-b\n  out-c\n")
                        } else {
                            format!("cmd {i}\n")
                        }
                    },
                ),
            );
        }
        assert!(log.toggle_commands());
        let toggled_expanded = log.lines();
        log.lock().redraw(0, 0);
        assert_eq!(toggled_expanded, log.lines());
        assert!(!log.toggle_commands());
        let toggled_folded = log.lines();
        log.lock().redraw(0, 0);
        assert_eq!(toggled_folded, log.lines());

        // Non-expandable block containing both complete lines and an unterminated final partial line.
        let partial = ScreenLog::default();
        partial.print_expandable(false, Box::new(|_, e| if e { "c1\nd1\n".into() } else { "c1\n".into() }));
        partial.print_expandable(false, Box::new(|_, e| if e { "c2\nd2\n".into() } else { "c2\n".into() }));
        partial.write("complete line\nunterminated tail");
        assert!(partial.toggle_commands());
        let got_exp = partial.lines();
        partial.lock().redraw(0, 0);
        assert_eq!(got_exp, partial.lines());
        assert!(got_exp.last().is_some_and(|l| l == "unterminated tail"));

        // Single expandable block preceded by an unterminated write must keep the prefix on toggle and update.
        let prefixed = ScreenLog::default();
        prefixed.write("prefix ");
        let idx = prefixed
            .print_expandable(false, Box::new(|_, e| if e { "long1\nlong2\n".into() } else { "short\n".into() }));
        assert_eq!(prefixed.lines(), vec!["prefix short", ""]);
        assert!(prefixed.toggle_commands());
        assert_eq!(prefixed.lines(), vec!["prefix long1", "long2", ""]);
        assert!(!prefixed.toggle_commands());
        assert_eq!(prefixed.lines(), vec!["prefix short", ""]);
        prefixed.update(idx);
        assert_eq!(prefixed.lines(), vec!["prefix short", ""]);
    }
}
