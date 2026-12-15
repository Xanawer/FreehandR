//! File totals, per-file counts and a bounded patch. Recalculate line lengths when the screen changes size.
use super::{clean, rich, seg, Line, Renderer};
use crate::tui::fit;
use crate::util::{s, splitlines};
use serde_json::Value;

const DIFF_LINES: usize = 400;

enum PatchItem {
    Header(String),
    Line(String),
    More(usize),
}

fn prepare_patch(raw: &str) -> Vec<PatchItem> {
    let mut items = Vec::new();
    let mut shown = 0usize;
    let mut diff_lines_seen = 0usize;
    let mut truncated = false;
    for line in splitlines(raw) {
        if truncated {
            let trimmed = line.strip_prefix('\x1b').map_or(line, |_| "");
            let starts_diff = if trimmed.is_empty() {
                clean(line).starts_with(['+', '-', ' ', '@'])
            } else {
                line.starts_with(['+', '-', ' ', '@'])
            };
            if starts_diff {
                diff_lines_seen += 1;
            }
            continue;
        }
        let cleaned = clean(line);
        if cleaned.starts_with(['+', '-', ' ', '@']) {
            diff_lines_seen += 1;
        }
        if cleaned.starts_with("diff --git ") {
            let header = cleaned.split_once(" b/").map_or(cleaned.as_str(), |(_, p)| p).to_owned();
            items.push(PatchItem::Header(header));
            continue;
        }
        if ["index ", "--- ", "+++ ", "new file mode", "deleted file mode", "old mode", "new mode", "similarity index"]
            .iter()
            .any(|s| cleaned.starts_with(s))
        {
            continue;
        }
        shown += 1;
        if shown > DIFF_LINES {
            truncated = true;
            continue;
        }
        items.push(PatchItem::Line(cleaned));
    }
    if truncated {
        items.push(PatchItem::More(diff_lines_seen.saturating_sub(DIFF_LINES).max(1)));
    }
    items
}

impl Renderer {
    pub fn diff(&mut self, diff: &Value, since: &str) {
        self.close_line();
        self.in_reply = false;
        self.printed = true;
        let lead = self.lead();
        let since = clean(since);
        let files = diff["files"].as_array().cloned().unwrap_or_default();
        let items = prepare_patch(s(diff, "patch"));
        self.layout(false, move |width, _| {
            let room = width.saturating_sub(4);
            let mut lines = summary(&files, &since, room);
            lines.extend(patch(&items, room));
            lines
                .into_iter()
                .map(|row| {
                    let mut line = lead.clone();
                    line.extend(row);
                    rich::truncate(line, width)
                })
                .collect()
        });
    }
}

fn summary(files: &[Value], since: &str, width: usize) -> Vec<Line> {
    let n = files.len();
    let total = |key: &str| files.iter().filter_map(|f| f[key].as_u64()).sum::<u64>();
    let head = format!("{n} file{} changed {since} · ", if n == 1 { "" } else { "s" });
    let mut lines = rich::wrap_tabs(
        &[
            seg(head, "dim"),
            seg(format!("+{}", total("added")), "ok"),
            seg(" ", ""),
            seg(format!("−{}", total("deleted")), "err"),
        ],
        width.max(1),
        4,
    );
    let rows: Vec<_> = files
        .iter()
        .map(|f| {
            let status = s(f, "status");
            let mark = seg(
                status,
                match status {
                    "A" => "ok",
                    "D" => "err",
                    _ => "warn",
                },
            );
            let path = fit(&clean(s(f, "path")).replace(['\t', '\n'], " "), width.saturating_sub(22).max(20));
            let number = |sign: &str, key: &str| match f[key].as_u64().unwrap_or_default() {
                0 => String::new(),
                v => format!("{sign}{v}"),
            };
            let added = if f["binary"] == true { "binary".to_string() } else { number("+", "added") };
            (mark, path, added, number("−", "deleted"))
        })
        .collect();
    let w = rows.iter().map(|r| rich::cell_len(&r.1)).max().unwrap_or_default();
    let a = rows.iter().map(|r| rich::cell_len(&r.2)).max().unwrap_or_default();
    let d = rows.iter().map(|r| rich::cell_len(&r.3)).max().unwrap_or_default();
    for (mark, path, added, deleted) in rows {
        let pad = " ".repeat(w - rich::cell_len(&path));
        lines.push(vec![
            mark,
            seg(format!("  {path}{pad}  "), ""),
            seg(format!("{added:>a$}"), "ok"),
            seg(format!("  {deleted:>d$}"), "err"),
        ]);
    }
    lines
}

fn patch(items: &[PatchItem], width: usize) -> Vec<Line> {
    let mut lines = Vec::with_capacity(items.len());
    for item in items {
        match item {
            PatchItem::Header(name) => {
                lines.push(vec![]);
                lines.push(vec![seg(name, "bold")]);
            }
            PatchItem::More(left) => {
                let msg = format!("… about {left} more lines · /diff PATH shows one file or folder");
                lines.push(vec![seg(msg, "dim")]);
            }
            PatchItem::Line(line) => {
                let expanded = rich::expand_tabs_str(line, 4);
                let mut cut = fit(&expanded, width.max(20));
                let style = if line.starts_with("@@") {
                    "diff.hunk"
                } else if line.starts_with(['+', '-']) {
                    cut += &" ".repeat(width.saturating_sub(rich::cell_len(&cut)));
                    if line.starts_with('+') {
                        "diff.add.sign"
                    } else {
                        "diff.del.sign"
                    }
                } else if line.starts_with('\\') || line.starts_with("Binary") {
                    "dim"
                } else {
                    ""
                };
                lines.push(vec![seg(cut, style)]);
            }
        }
    }
    lines
}
