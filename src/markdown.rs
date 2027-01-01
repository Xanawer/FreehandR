//! Markdown in the terminal, laid out the way the Python Freehand shows it: rich's `Markdown` with the Freehand's
//! own elements (`ui.Md`). Headings are bold without their #s, code blocks unindented and unboxed, list items take
//! "-" and "1.", tables sit in full boxes and a rule is "---". pulldown-cmark parses it, with the two extensions
//! rich turns on in markdown-it: tables and strikethrough.

mod syntax;

use crate::rich::{self, seg, under, Line, Seg};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::iter::Peekable;

/// A block of the document, as rich's elements hold it.
#[derive(Debug, Clone)]
enum Block {
    /// A paragraph or a heading: its text, wrapped to the width.
    Text(Vec<Seg>),
    Code {
        runs: Line,
        tab_size: usize,
    },
    Quote {
        style: String,
        blocks: Vec<Block>,
    },
    List {
        start: Option<u64>,
        items: Vec<Item>,
    },
    Rule(String),
    Table {
        head: Vec<Cell>,
        rows: Vec<Vec<Cell>>,
    },
    /// HTML, which rich leaves out; it still counts as a block for the blank lines between blocks.
    Html,
}

#[derive(Debug, Clone)]
struct Item {
    style: String,
    blocks: Vec<Block>,
}

#[derive(Debug, Clone)]
struct Cell {
    text: Vec<Seg>,
    align: Alignment,
}

pub(crate) fn web_link(s: &str) -> bool {
    s.len() <= 2000
        && (s.starts_with("https://") || s.starts_with("http://"))
        && !s.chars().any(|c| c.is_whitespace() || c.is_control())
        && url::Url::parse(s).is_ok_and(|u| u.host().is_some())
}

fn is_inline(ev: &Event) -> bool {
    match ev {
        Event::Text(_)
        | Event::Code(_)
        | Event::SoftBreak
        | Event::HardBreak
        | Event::InlineHtml(_)
        | Event::FootnoteReference(_)
        | Event::TaskListMarker(_) => true,
        Event::Start(t) => {
            matches!(t, Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. } | Tag::Image { .. })
        }
        Event::End(t) => {
            matches!(t, TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link | TagEnd::Image)
        }
        _ => false,
    }
}

struct Reader<'a> {
    events: Peekable<Parser<'a>>,
    color: bool,
    /// rich's style stack flattened into one buffer, with previous byte lengths for O(1) push/pop.
    style_buf: String,
    style_lens: Vec<usize>,
}

impl Reader<'_> {
    fn style(&self) -> &str {
        &self.style_buf
    }

    fn push_style(&mut self, name: &str) {
        self.style_lens.push(self.style_buf.len());
        if !name.is_empty() {
            if !self.style_buf.is_empty() {
                self.style_buf.push(' ');
            }
            self.style_buf.push_str(name);
        }
    }

    fn pop_style(&mut self) {
        if let Some(len) = self.style_lens.pop() {
            self.style_buf.truncate(len);
        }
    }

    fn with<T>(&mut self, name: &str, f: impl FnOnce(&mut Self) -> T) -> T {
        self.push_style(name);
        let out = f(self);
        self.pop_style();
        out
    }

    /// The blocks up to the end of the container being read (or of the document).
    fn blocks(&mut self) -> Vec<Block> {
        let mut out = vec![];
        while let Some(ev) = self.events.peek() {
            if is_inline(ev) {
                // a tight list item's text comes without a paragraph; markdown-it gives it a hidden one
                let text = self.with("markdown.paragraph", |r| r.inline(true));
                out.push(Block::Text(text));
                continue;
            }
            match self.events.next().unwrap() {
                Event::End(_) => break,
                Event::Rule => out.push(Block::Rule(under(self.style(), "markdown.hr"))),
                Event::Start(tag) => match tag {
                    Tag::Paragraph => out.push(Block::Text(self.with("markdown.paragraph", |r| r.inline(false)))),
                    Tag::Heading { level, .. } => {
                        let name = match level as usize {
                            1 => "markdown.h1",
                            2 => "markdown.h2",
                            3 => "markdown.h3",
                            4 => "markdown.h4",
                            5 => "markdown.h5",
                            _ => "markdown.h6",
                        };
                        out.push(Block::Text(self.with(name, |r| r.inline(false))));
                    }
                    Tag::BlockQuote(_) => {
                        let (style, blocks) = self.with("markdown.block_quote", |r| (r.style().to_owned(), r.blocks()));
                        out.push(Block::Quote { style, blocks });
                    }
                    Tag::CodeBlock(kind) => {
                        let lang = match kind {
                            CodeBlockKind::Fenced(info) => info.trim().split(' ').next().unwrap_or("").to_string(),
                            CodeBlockKind::Indented => String::new(),
                        };
                        let code = self.code();
                        let code = code.trim_end();
                        if matches!(lang.as_str(), "" | "text" | "default" | "plaintext") {
                            out.push(Block::Code { runs: vec![seg(code, "markdown.code")], tab_size: 8 });
                        } else {
                            let runs = if self.color { syntax::highlight(&lang, code) } else { None };
                            out.push(Block::Code { runs: runs.unwrap_or_else(|| vec![seg(code, "")]), tab_size: 4 });
                        }
                    }
                    Tag::List(start) => out.push(Block::List { start, items: self.items() }),
                    Tag::Table(aligns) => out.push(self.table(&aligns)),
                    Tag::HtmlBlock => {
                        self.skip();
                        out.push(Block::Html);
                    }
                    _ => self.skip(),
                },
                _ => {}
            }
        }
        out
    }

    /// Everything up to the end of the element just started.
    fn skip(&mut self) {
        let mut depth = 1;
        while depth > 0 {
            match self.events.next() {
                Some(Event::Start(_)) => depth += 1,
                Some(Event::End(_)) => depth -= 1,
                None => break,
                _ => {}
            }
        }
    }

    fn code(&mut self) -> String {
        let mut code = String::new();
        loop {
            match self.events.next() {
                Some(Event::Text(t)) => code.push_str(&t),
                Some(Event::End(_)) | None => break,
                _ => {}
            }
        }
        code
    }

    fn items(&mut self) -> Vec<Item> {
        let mut items = vec![];
        loop {
            match self.events.next() {
                Some(Event::Start(Tag::Item)) => {
                    let (style, blocks) = self.with("markdown.item", |r| (r.style().to_owned(), r.blocks()));
                    items.push(Item { style, blocks });
                }
                Some(Event::End(_)) | None => break,
                _ => {}
            }
        }
        items
    }

    fn table(&mut self, aligns: &[Alignment]) -> Block {
        let (mut head, mut rows, mut row) = (vec![], vec![], vec![]);
        loop {
            match self.events.next() {
                Some(Event::End(TagEnd::TableHead)) => head = std::mem::take(&mut row),
                Some(Event::End(TagEnd::TableRow)) => rows.push(std::mem::take(&mut row)),
                Some(Event::Start(Tag::TableCell)) => {
                    let align = aligns.get(row.len()).copied().unwrap_or(Alignment::None);
                    row.push(Cell { text: self.inline(false), align });
                }
                Some(Event::End(TagEnd::Table)) | None => break,
                _ => {}
            }
        }
        Block::Table { head, rows }
    }

    /// The text of a paragraph, heading or table cell, up to its end (*implicit*: up to the next block).
    fn inline(&mut self, implicit: bool) -> Vec<Seg> {
        let mut out = vec![];
        // the links being read: rich keeps a link's text plain and shows its address after it
        let mut links: Vec<(String, String)> = vec![];
        while let Some(ev) = self.events.peek() {
            if implicit && !is_inline(ev) {
                break;
            }
            match self.events.next().unwrap() {
                Event::Text(t) => self.text(&mut out, &mut links, &t),
                Event::Code(t) => {
                    self.push_style("markdown.code");
                    self.text(&mut out, &mut links, &t);
                    self.pop_style();
                }
                Event::SoftBreak => self.text(&mut out, &mut links, " "),
                Event::HardBreak => self.text(&mut out, &mut links, "\n"),
                Event::Start(Tag::Emphasis) => self.push_style("markdown.em"),
                Event::Start(Tag::Strong) => self.push_style("markdown.strong"),
                Event::Start(Tag::Strikethrough) => self.push_style("markdown.s"),
                Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => {
                    self.pop_style();
                }
                Event::Start(Tag::Link { dest_url, .. }) => links.push((String::new(), dest_url.to_string())),
                Event::End(TagEnd::Link) => {
                    if let Some((text, url)) = links.pop() {
                        let address = url.strip_prefix("mailto:").unwrap_or(&url);
                        let same = percent_encoding::percent_decode_str(address).decode_utf8_lossy() == text;
                        let target = if web_link(&url) { format!(" web={url}") } else { String::new() };
                        let label = if target.is_empty() { "dim" } else { "markdown.link" };
                        self.with(&format!("{label}{target}"), |r| r.text(&mut out, &mut links, &text));
                        if !same {
                            self.text(&mut out, &mut links, " (");
                            self.with(&format!("markdown.link_url{target}"), |r| r.text(&mut out, &mut links, &url));
                            self.text(&mut out, &mut links, ")");
                        }
                    }
                }
                Event::Start(Tag::Image { dest_url, .. }) => {
                    let mut alt = String::new();
                    loop {
                        match self.events.next() {
                            Some(Event::Text(t) | Event::Code(t)) => alt.push_str(&t),
                            Some(Event::End(TagEnd::Image)) | None => break,
                            _ => {}
                        }
                    }
                    if alt.is_empty() {
                        alt = dest_url.trim_matches('/').rsplit('/').next().unwrap_or("").to_string();
                    }
                    self.text(&mut out, &mut links, &format!("\u{1f306} {alt} "));
                }
                Event::End(_) if !implicit => break,
                _ => {}
            }
        }
        out
    }

    /// *t* where rich puts it: into the link being read, else into the text in the current style.
    fn text(&self, out: &mut Vec<Seg>, links: &mut [(String, String)], t: &str) {
        if let Some((text, _)) = links.last_mut() {
            text.push_str(t);
            return;
        }
        let style = self.style();
        match out.last_mut() {
            Some(last) if last.style == style => last.text.push_str(t),
            _ => out.push(seg(t, style)),
        }
    }
}

/// Pre-warm bundled syntax grammars on a background thread so the first code block doesn't stall.
pub(crate) fn warm_syntax() {
    syntax::warm();
}

/// *text* as Markdown, in lines at most *width* cells wide: rich's blocks with a blank line between them (none
/// after a rule), and without padding at the ends of lines.
pub fn render(text: &str, width: usize) -> Vec<Line> {
    parse(text, true).render(width, false)
}

/// Parse and highlight before locking the screen log. Resizing only needs to repeat the layout.
pub(crate) struct Document(Vec<Block>);

pub(crate) fn parse(text: &str, color: bool) -> Document {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let mut reader = Reader {
        events: Parser::new_ext(text, opts).peekable(),
        color,
        style_buf: String::with_capacity(48),
        style_lens: Vec::with_capacity(8),
    };
    Document(reader.blocks())
}

impl Document {
    pub(crate) fn render(&self, width: usize, marked: bool) -> Vec<Line> {
        let mut out = vec![];
        let mut new_line = false;
        for b in &self.0 {
            if new_line {
                out.push(vec![]);
            }
            out.extend(block(b, width, marked));
            new_line = !matches!(b, Block::Rule(_));
        }
        out
    }
}

/// The blocks inside a quote or a list item: one after another, without blank lines (rich's `Renderables`).
fn stack(blocks: &[Block], width: usize, marked: bool) -> Vec<Line> {
    blocks.iter().flat_map(|b| block(b, width, marked)).collect()
}

fn prefixed(mark: Seg, line: Line) -> Line {
    let mut out = vec![mark];
    out.extend(line);
    out
}

fn styled(line: Line, style: &str) -> Line {
    line.into_iter().map(|s| seg(s.text, under(style, &s.style))).collect()
}

fn block(b: &Block, width: usize, marked: bool) -> Vec<Line> {
    let width = width.max(1);
    match b {
        Block::Text(text) => rich::wrap_for(text, width, 8, marked),
        Block::Code { runs, tab_size } => rich::wrap_for(runs, width, *tab_size, marked),
        Block::Quote { style, blocks } => stack(blocks, width.saturating_sub(4), marked)
            .into_iter()
            .map(|l| prefixed(seg("\u{258c} ", style.clone()), styled(l, style)))
            .collect(),
        Block::List { start, items } => list(*start, items, width, marked),
        Block::Rule(style) => vec![vec![seg("---", style.clone())]],
        Block::Table { head, rows } => table(head, rows, width),
        Block::Html => vec![],
    }
}

/// The Freehand's `_ListItem`: "- " before a bullet item, "N." left-aligned in the width of the list's last
/// number plus two before a numbered one (rich counts one past the last item).
fn list(start: Option<u64>, items: &[Item], width: usize, marked: bool) -> Vec<Line> {
    let mut out = vec![];
    match start {
        None => {
            for it in items {
                for (i, l) in stack(&it.blocks, width.saturating_sub(2), marked).into_iter().enumerate() {
                    let mark = seg(if i == 0 { "- " } else { "  " }, "markdown.item.bullet");
                    out.push(prefixed(mark, styled(l, &it.style)));
                }
            }
        }
        Some(first) => {
            let last = first + items.len() as u64;
            let w = last.to_string().len() + 2;
            for (k, it) in items.iter().enumerate() {
                for (i, l) in stack(&it.blocks, width.saturating_sub(w), marked).into_iter().enumerate() {
                    let mark = if i == 0 { format!("{:<w$}", format!("{}.", first + k as u64)) } else { " ".repeat(w) };
                    out.push(prefixed(seg(mark, "markdown.item.number"), styled(l, &it.style)));
                }
            }
        }
    }
    out
}

/// Column measurements include one space on each side. Rich shrinks the widest columns together
/// until the table fits, rounding each share of the remaining excess to the nearest even integer.
fn widths(head: &[Cell], rows: &[Vec<Cell>], width: usize) -> Vec<usize> {
    let count = head.len().max(rows.iter().map(Vec::len).max().unwrap_or(0));
    let room = width.saturating_sub(count + 1);
    let mut widths = vec![2.min(room); count];
    for row in std::iter::once(head).chain(rows.iter().map(Vec::as_slice)) {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max((rich::line_len(&cell.text) + 2).min(room));
        }
    }
    let mut excess = widths.iter().sum::<usize>().saturating_sub(room);
    while excess > 0 {
        let widest = *widths.iter().max().unwrap();
        let next = widths.iter().copied().filter(|&w| w < widest).max().unwrap_or(0);
        let mut remaining = widths.iter().filter(|&&w| w == widest).count();
        for w in widths.iter_mut().filter(|w| **w == widest) {
            let share = (excess as f64 / remaining as f64).round_ties_even() as usize;
            let shrink = share.min(widest - next);
            *w -= shrink;
            excess -= shrink;
            remaining -= 1;
        }
    }
    widths
}

fn table_row(cells: &[Cell], widths: &[usize], heading: bool) -> Vec<Line> {
    let mut columns = vec![];
    let mut height = 1;
    for (i, &w) in widths.iter().enumerate() {
        let align = if heading { Alignment::Center } else { cells.get(i).map_or(Alignment::None, |c| c.align) };
        let text = cells.get(i).map_or(&[][..], |c| &c.text);
        let lines = rich::cell_lines(text, w.saturating_sub(2), matches!(align, Alignment::Center | Alignment::Right));
        height = height.max(lines.len());
        columns.push((align, lines));
    }

    let edge = seg("│", "markdown.table.border");
    let mut result = vec![vec![edge.clone()]; height];
    for ((align, lines), &w) in columns.into_iter().zip(widths) {
        // Short headings sit on the last header line. Body cells start on the first line of the row.
        let skip = if heading { height - lines.len() } else { 0 };
        let mut pieces = lines.into_iter();
        for (i, row) in result.iter_mut().enumerate() {
            let text = if i < skip { None } else { pieces.next() };
            if let Some(text) = text.filter(|_| w > 2) {
                let space = w - rich::line_len(&text) - 2;
                let left = match align {
                    Alignment::Center => space / 2,
                    Alignment::Right => space,
                    Alignment::Left | Alignment::None => 0,
                };
                row.push(seg(" ".repeat(left + 1), ""));
                row.extend(if heading { styled(text, "markdown.table.header") } else { text });
                row.push(seg(" ".repeat(space - left + 1), ""));
            } else if w > 0 {
                row.push(seg(" ".repeat(w), ""));
            }
            row.push(edge.clone());
        }
    }
    result
}

fn table(head: &[Cell], rows: &[Vec<Cell>], width: usize) -> Vec<Line> {
    let widths = widths(head, rows, width);
    let parts: Vec<_> = widths.iter().map(|&w| "─".repeat(w)).collect();
    let rule =
        |l: &str, m: &str, r: &str| -> Line { vec![seg(format!("{l}{}{r}", parts.join(m)), "markdown.table.border")] };
    let mid = (!head.is_empty() || rows.len() > 1).then(|| rule("├", "┼", "┤"));
    let mut out = Vec::with_capacity(rows.len() * 2 + 4);
    out.push(rule("┌", "┬", "┐"));
    if !head.is_empty() {
        out.extend(table_row(head, &widths, true));
        out.push(mid.clone().unwrap());
    }
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            out.push(mid.clone().unwrap());
        }
        out.extend(table_row(row, &widths, false));
    }
    out.push(rule("└", "┴", "┘"));
    if width <= widths.len() {
        return out.into_iter().map(|line| rich::truncate(line, width)).collect();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &str, width: usize) -> Vec<String> {
        render(text, width).iter().map(|l| rich::plain(l)).collect()
    }

    #[test]
    fn paragraphs_join_their_lines_and_are_set_apart() {
        assert_eq!(plain("one\ntwo\n\nthree", 40), ["one two", "", "three"]);
    }

    #[test]
    fn lists_take_a_dash_or_a_number() {
        assert_eq!(plain("- a\n- b\n  - c", 40), ["- a", "- b", "  - c"]);
        assert_eq!(plain("1. a\n2. b", 40), ["1. a", "2. b"]);
    }

    #[test]
    fn links_show_their_address() {
        assert_eq!(plain("see [the docs](https://x.dev)", 60), ["see the docs (https://x.dev)"]);
        assert_eq!(
            plain("[app/main.py](app/main.py) and [a b.py](a%20b.py) or <https://y.dev>", 80),
            ["app/main.py and a b.py or https://y.dev"]
        );
    }

    #[test]
    fn fenced_code_follows_the_upstream_syntax_roles_without_changing_the_source() {
        let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!("../tests/data/syntax.json")).unwrap();
        let mut differences = vec![];
        for case in cases {
            let source = case["source"].as_str().unwrap();
            let lines = render(source, 150);
            let output = lines.iter().map(|line| rich::plain(line)).collect::<Vec<_>>().join("\n");
            assert_eq!(output, source.split_once('\n').unwrap().1.strip_suffix("\n```").unwrap());
            let mut runs: Vec<(String, String)> = vec![];
            for part in lines.into_iter().flatten() {
                let text: String = part.text.split_whitespace().collect();
                if text.is_empty() {
                    continue;
                }
                let role = part.style.replace("markdown.code", "code");
                if let Some((previous, _)) = runs.last_mut().filter(|(_, r)| r == &role) {
                    previous.push_str(&text);
                } else {
                    runs.push((text, role));
                }
            }
            if serde_json::json!(runs) != case["runs"] {
                differences.push(format!("{}: {runs:?}", case["language"]));
            }
        }
        assert!(differences.is_empty(), "{}", differences.join("\n"));
    }

    #[test]
    fn tables_center_their_headings_and_align_cells_as_their_columns_say() {
        // what the Python Freehand's Md printed for the same table, 40 cells wide, but for the blank line rich
        // puts before a table that opens the text: the reply's gutter drops it, in Python as here
        let text = "| h1 | h2 | h3 |\n|:--|:-:|--:|\n| a | bbbbbb | c |\n| dddd | e | ffff |";
        let want = [
            "┌──────┬────────┬──────┐",
            "│  h1  │   h2   │  h3  │",
            "├──────┼────────┼──────┤",
            "│ a    │ bbbbbb │    c │",
            "├──────┼────────┼──────┤",
            "│ dddd │   e    │ ffff │",
            "└──────┴────────┴──────┘",
        ];
        assert_eq!(plain(text, 40), want);
    }
}
