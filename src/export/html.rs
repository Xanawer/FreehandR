//! Self-contained HTML exports use the same journal as resume. Treat model text and terminal output as data.
use super::{timeline_and_pictures, OutputReader};
use crate::runtime::{agent::VERSION, images::image_mime};
use crate::util::{self, commas, s, splitlines, truthy};
use crate::{pyjson, questions, render, session};
use base64::{engine::general_purpose::STANDARD, Engine};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const CSS: &str = include_str!("../../assets/export.css");
const MAX_OUTPUT_LINES: usize = 400;
const MAX_IMAGE: u64 = 8_000_000;

fn escape_into(out: &mut String, v: &str) {
    let bytes = v.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let rep = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&#x27;",
            _ => continue,
        };
        if start < i {
            out.push_str(&v[start..i]);
        }
        out.push_str(rep);
        start = i + 1;
    }
    if start < bytes.len() {
        out.push_str(&v[start..]);
    }
}

fn escape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    escape_into(&mut out, v);
    out
}

fn safe_image(value: &str) -> bool {
    let Some((prefix, _)) = value.split_once(':') else { return true };
    if prefix.contains(['/', '?', '#']) {
        return true;
    }
    let scheme = prefix.chars().filter(|c| !c.is_whitespace() && !c.is_control()).collect::<String>().to_lowercase();
    let inline = ["png", "jpeg", "gif", "webp"].map(|kind| format!("data:image/{kind};base64,"));
    matches!(scheme.as_str(), "http" | "https") || inline.iter().any(|p| value.starts_with(p))
}

fn markdown(text: &str) -> String {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    // A link to a file of the project leads nowhere from a page that was sent to someone: only its words are kept.
    let leads = |url: &str| {
        let url = url.to_ascii_lowercase();
        ["http://", "https://", "mailto:", "#"].iter().any(|p| url.starts_with(p))
    };
    let mut linked = false;
    let events = Parser::new_ext(text, options).map(move |mut event| {
        match &mut event {
            Event::Start(Tag::CodeBlock(kind)) => {
                let name = match kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or(""),
                    CodeBlockKind::Indented => "",
                };
                let label =
                    if name.is_empty() { String::new() } else { format!("<div class=\"lang\">{}</div>", escape(name)) };
                return Event::Html(format!("<div class=\"code\">{label}<pre><code>").into());
            }
            Event::End(TagEnd::CodeBlock) => return Event::Html("</code></pre></div>\n".into()),
            Event::Start(Tag::Link { dest_url, .. }) => {
                linked = leads(dest_url);
                if !linked {
                    return Event::Text("".into());
                }
            }
            Event::End(TagEnd::Link) if !linked => return Event::Text("".into()),
            Event::Start(Tag::HtmlBlock) => return Event::Start(Tag::Paragraph),
            Event::End(TagEnd::HtmlBlock) => return Event::End(TagEnd::Paragraph),
            Event::Html(data) | Event::InlineHtml(data) => return Event::Text(data.clone()),
            Event::Start(Tag::Image { dest_url, .. }) if !safe_image(dest_url) => *dest_url = "".into(),
            _ => {}
        }
        event
    });
    let mut out = String::new();
    pulldown_cmark::html::push_html(&mut out, events);
    commonmark_layout(&out)
}

/// Match markdown-it's choice of tags, table lines and entities. Only the renderer can create a literal tag.
fn commonmark_layout(html: &str) -> String {
    let mut formatted = String::with_capacity(html.len());
    let mut rest = html;
    while let Some((before, tail)) = rest.split_once('<') {
        formatted += &before.replace('"', "&quot;");
        let Some((tag, after)) = tail.split_once('>') else { return html.into() };
        rest = after;
        match tag {
            "del" => formatted += "<s>",
            "/del" => formatted += "</s>",
            "table" | "thead" | "/thead" | "tr" | "/th" | "/td" | "/tbody" => {
                formatted += &format!("<{tag}>\n");
            }
            "/tr" if after.starts_with("</thead>") => formatted += "</tr>\n",
            t if t.starts_with("th style=") || t.starts_with("td style=") => {
                formatted += &format!("<{}>", t.replace("text-align: ", "text-align:"));
            }
            _ => {
                formatted.push('<');
                formatted += tag;
                formatted.push('>');
            }
        }
    }
    formatted += &rest.replace('"', "&quot;");
    formatted
}

fn image(path: &Path) -> Option<String> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_IMAGE {
        return None;
    }
    let mut data = vec![];
    file.take(MAX_IMAGE + 1).read_to_end(&mut data).ok()?;
    let mime = image_mime(&data);
    if mime.is_empty() || data.len() as u64 > MAX_IMAGE {
        return None;
    }
    let name = escape(&path.file_name()?.to_string_lossy());
    let body = STANDARD.encode(data);
    Some(format!(r#"<img class="att" alt="{name}" src="data:{mime};base64,{body}">"#))
}

pub fn stored_images(dir: &Path) -> Vec<PathBuf> {
    let folder = dir.join("images");
    if !folder.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return vec![];
    }
    let mut paths: Vec<_> = fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path()).collect();
    paths.sort();
    paths
}

/// One step: what it was for, or the command itself (`code`) when the model did not say.
fn tool(ok: bool, name: &str, side: &str, body: &str, code: bool) -> String {
    let name = if code { format!("<code>{}</code>", escape(name)) } else { escape(name) };
    let bad = if ok { "" } else { " bad" };
    format!(
        "<div class=\"entry\"><details class=\"tool\"><summary><span class=\"name\">{name}</span>\
        <span class=\"side{bad}\">{}</span></summary><div class=\"body\">{body}</div></details></div>",
        escape(side)
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Step,
    Failed,
    Reply,
    Note,
}

/// A turn as the app shows it: everything up to its last step in one line, then the reply. With no reply after the
/// work, the work is all there is to read, and stays open.
fn folded(turn: &mut Vec<(Kind, String)>, took: f64, out: &mut Vec<String>) {
    let step = |k: &Kind| matches!(k, Kind::Step | Kind::Failed);
    let work = turn.iter().rposition(|(k, _)| step(k)).map_or(0, |i| i + 1);
    let mut rest = turn.split_off(work);
    let inside = std::mem::take(turn);
    if work > 0 {
        let count = |test: &dyn Fn(&Kind) -> bool| inside.iter().filter(|(k, _)| test(k)).count();
        let (steps, failed) = (count(&step), count(&|k| *k == Kind::Failed));
        let open = if rest.iter().any(|(k, _)| *k == Kind::Reply) { "" } else { " open" };
        let worked = if took >= 1. { format!("Worked for {}", render::duration(took)) } else { "Worked".into() };
        let mut label = format!("<span>{worked}</span><span>{steps} step{}</span>", if steps == 1 { "" } else { "s" });
        if failed > 0 {
            label += &format!("<span>{failed} failed</span>");
        }
        let inside: Vec<_> = inside.into_iter().map(|(_, html)| html).collect();
        out.push(format!(
            "<details class=\"entry work\"{open}><summary>{label}</summary><div class=\"steps\">{}</div></details>",
            inside.join("\n")
        ));
    }
    out.extend(rest.drain(..).map(|(_, html)| html));
}

fn arg<'a>(entry: &'a Value, key: &str) -> &'a str {
    let args = &entry["args"];
    args[key].as_str().filter(|v| !v.is_empty()).unwrap_or_else(|| s(args, "_truncated"))
}

fn bash(outputs: &OutputReader, e: &Value) -> (Kind, String) {
    let r = &e["result"];
    let command = arg(e, "command");
    let killed = truthy(r.get("killed"));
    let ok = r["exit_code"] == 0 && !killed;
    let mut side = if !truthy(Some(r)) {
        "interrupted".to_string()
    } else if killed {
        "killed (timeout)".to_string()
    } else {
        format!("exit {}", r["exit_code"].as_i64().map_or("None".into(), |v| v.to_string()))
    };
    let mut took = String::new();
    if !r["duration_s"].is_null() {
        took = format!("{}s", pyjson::dumps(&r["duration_s"]));
        side += &format!(" · {took}");
    }
    let output = outputs.bash_output(e);
    let lines: Vec<_> = splitlines(output.trim_end_matches('\n')).collect();
    let mut body = format!("<pre class=\"out\"><code>$ {}</code></pre>", escape(command));
    if !lines.is_empty() {
        let text = if lines.len() <= MAX_OUTPUT_LINES {
            lines.join("\n")
        } else {
            let half = MAX_OUTPUT_LINES / 2;
            format!(
                "{}\n… {} lines …\n{}",
                lines[..half].join("\n"),
                lines.len() - MAX_OUTPUT_LINES,
                lines[lines.len() - half..].join("\n")
            )
        };
        body += &format!("<pre class=\"out\">{}</pre>", escape(&text));
    }
    let said = s(&e["args"], "description").split_whitespace().collect::<Vec<_>>().join(" ");
    let first = splitlines(command).next().unwrap_or("");
    let failed = truthy(Some(r)) && !ok; // one that was interrupted did not fail
    let name = if said.is_empty() { first } else { &said };
    let html = tool(!failed, name, if ok { &took } else { &side }, &body, said.is_empty());
    (if failed { Kind::Failed } else { Kind::Step }, html)
}

fn relative(cwd: &Path, path: &str) -> String {
    if let Ok(p) = Path::new(path).strip_prefix(cwd) {
        if p.as_os_str().is_empty() {
            ".".into()
        } else {
            p.to_string_lossy().into_owned()
        }
    } else {
        path.into()
    }
}

fn patch(cwd: &Path, e: &Value) -> (Kind, String) {
    let r = &e["result"];
    let ok = r["ok"] != false;
    let mut files: Vec<_> = r["files"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let infer = files.is_empty();
    let (mut adds, mut dels) = (0, 0);
    let mut body = "<div class=\"diff\">".to_string();
    for line in splitlines(arg(e, "patch")) {
        if matches!(line, "*** Begin Patch" | "*** End Patch") {
            continue;
        }
        if infer {
            if let Some((kind, path)) = line.split_once(':') {
                if matches!(kind, "*** Update File" | "*** Add File" | "*** Delete File") {
                    files.push(path.trim());
                }
            }
        }
        let class = if line.starts_with("***") || line.starts_with("@@") {
            "f"
        } else if line.starts_with('+') {
            adds += 1;
            "a"
        } else if line.starts_with('-') {
            dels += 1;
            "d"
        } else {
            ""
        };
        body.push_str("<div class=\"");
        body.push_str(class);
        body.push_str("\">");
        if line.is_empty() {
            body.push(' ');
        } else {
            escape_into(&mut body, line);
        }
        body.push_str("</div>");
    }
    body += "</div>";
    if !ok {
        body += &format!("<pre class=\"out\">{}</pre>", escape(s(r, "error")));
    }
    let paths = files.iter().map(|f| relative(cwd, f)).collect::<Vec<_>>().join(", ");
    let html = tool(ok, &format!("Edit {paths}"), &format!("+{adds} −{dels}"), &body, false);
    (if ok { Kind::Step } else { Kind::Failed }, html)
}

fn stats(meta: &Value) -> String {
    if !truthy(Some(meta)) {
        return String::new();
    }
    let number = |key: &str| meta[key].as_u64().unwrap_or(0);
    let count = |key: &str, word: &str| {
        let n = number(key);
        format!("{} {word}{}", commas(n), if n == 1 { "" } else { "s" })
    };
    let input = number("input_tokens");
    let cached = match input {
        0 => String::new(),
        _ => format!(" ({:.0}% cached)", 100. * number("cached_tokens") as f64 / input as f64),
    };
    let cost = format!("${:.2}", meta["cost_usd"].as_f64().unwrap_or(0.0));
    let mut facts = vec![
        count("model_calls", "model call"),
        count("tool_calls", "tool call"),
        format!("{} tokens in{cached}", commas(input)),
        format!("{} out", commas(number("output_tokens"))),
        match (meta["cost_known"] == false, meta["auth"] == "chatgpt") {
            (true, _) => "cost unknown".into(),
            (_, true) => format!("≈{cost} at API prices"),
            _ => cost,
        },
    ];
    if number("transcript_edits") > 0 {
        facts.push(count("transcript_edits", "context edit"));
    }
    facts.join(" · ")
}

fn note(text: &str) -> (Kind, String) {
    (Kind::Note, format!("<div class=\"note\">{}</div>", escape(text)))
}

pub fn export_html(dir: &Path) -> String {
    let info = session::info(dir);
    let cfg = util::read_json(&dir.join("config.json")).unwrap_or_default();
    let id = escape(&dir.file_name().unwrap_or_default().to_string_lossy());
    let title = info.as_ref().map(|s| &s.title).filter(|t| !t.is_empty()).map_or_else(|| id.clone(), |t| escape(t));
    let cwd = PathBuf::from(info.as_ref().and_then(|s| s.cwd()).unwrap_or_default());
    let started = info.as_ref().and_then(|s| s.data.get("created")).and_then(Value::as_str).unwrap_or("");
    let started = util::clip(&started.replace('T', " "), 16);
    let (events, mut images) = timeline_and_pictures(dir);
    let outputs = OutputReader::new(dir);
    let canonical_cwd = cwd.is_absolute().then(|| cwd.canonicalize().ok()).flatten();
    let mut entries = Vec::with_capacity(events.len());
    let mut turn = vec![]; // since the person's latest message
    let (mut began, mut ended) = (0.0, 0.0_f64);
    let took = |began: f64, ended: f64| if began > 0. { ended - began } else { 0. };
    for e in events {
        let text = s(&e, "text");
        let at = [&e["ts"], &e["result"]["ts"]].into_iter().filter_map(Value::as_f64).fold(0.0, f64::max);
        if e["kind"] != "user" {
            ended = ended.max(at);
        }
        let item = match s(&e, "kind") {
            "user" => {
                folded(&mut turn, took(began, ended), &mut entries);
                (began, ended) = (at, at);
                // As in the app: what the person sent is a bubble on the right, which needs no label.
                let label =
                    if e["queued"] == true { "<div class=\"label\">Sent while the model worked</div>" } else { "" };
                let pics: String = images.next().into_iter().flatten().filter_map(|p| image(&p)).collect();
                entries.push(format!(
                    "<div class=\"entry mine\">{label}<div class=\"you\">{}</div>{pics}</div>",
                    escape(questions::said(text))
                ));
                continue;
            }
            "shared" => {
                let label = "<div class=\"label\">You · shared output</div>";
                (Kind::Note, format!("<div class=\"entry\">{label}<pre class=\"out\">{}</pre></div>", escape(text)))
            }
            "assistant" => (Kind::Reply, format!("<div class=\"entry reply\">{}</div>", markdown(text))),
            questions::TOOL => {
                let result = s(&e["result"], "result");
                let body = format!("<pre class=\"out\">{}</pre>", escape(&questions::receipt(result).1));
                (Kind::Step, tool(true, "Asked you", questions::receipt(result).0, &body, false))
            }
            "bash" => bash(&outputs, &e),
            "apply_patch" => patch(&cwd, &e),
            "view_image" => {
                let r = &e["result"];
                let path = r["path"].as_str().unwrap_or_else(|| s(&e["args"], "path"));
                let ok = r["ok"] != false;
                // A copied or edited journal cannot read unrelated files into an export.
                let local = cwd.join(path);
                let in_project =
                    canonical_cwd.as_ref().is_some_and(|root| local.canonicalize().is_ok_and(|p| p.starts_with(root)));
                let pic = if ok && in_project { image(&local).unwrap_or_default() } else { String::new() };
                let html = tool(ok, &format!("View {}", relative(&cwd, path)), "", &pic, false);
                (if ok { Kind::Step } else { Kind::Failed }, html)
            }
            "finish" => {
                let cut = if e["partial"] == true {
                    "<p class=\"note\">… the rest of this reply was not kept in the log</p>"
                } else {
                    ""
                };
                let html = markdown(s(&e, "summary"));
                (Kind::Reply, format!("<div class=\"entry done reply\">{html}{cut}</div>"))
            }
            "edit" if truthy(e.get("viewed")) => {
                let viewed = e["viewed"].as_array().map(Vec::as_slice).unwrap_or_default();
                (Kind::Step, tool(true, &format!("View {}", render::viewed_note(viewed)), "", "", false))
            }
            "edit" => {
                let who = if e["you"] == true { "You edited the context" } else { "The model edited its context" };
                note(&format!("✂ {who}: {}", render::edit_note(&e)))
            }
            "compaction" | "compaction_failed" => note(&render::compaction_note(&e)),
            "interrupt" => note("Interrupted"),
            "refusal" => note("The model declined to continue"),
            _ => continue,
        };
        turn.push(item);
    }
    folded(&mut turn, took(began, ended), &mut entries);
    let stats = info.map(|s| stats(&Value::Object(s.meta))).unwrap_or_default();
    let place = cwd.to_string_lossy();
    let started = if started.is_empty() { started } else { format!("started {started}") };
    let about = [s(&cfg, "model"), s(&cfg, "reasoning_effort"), &place, &started];
    let about = about.into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" · ");
    let facts: String = [about, stats]
        .iter()
        .filter(|line| !line.is_empty())
        .map(|line| format!("<div class=\"meta\">{}</div>", escape(line)))
        .collect();
    let date = util::strftime_local("%Y-%m-%d %H:%M");
    let body = entries.join("\n");
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
        <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
        <title>{title} · Freehand</title><style>{CSS}</style></head><body><main>\
        <header><h1>{title}</h1>{facts}</header>{body}\
        <footer>Exported from Freehand {VERSION} on {date} · session {id}</footer></main></body></html>\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turns_work_folds_into_one_line_above_its_reply() {
        let step = |k, t: &str| (k, t.to_string());
        let mut out = vec![];
        let mut turn =
            vec![step(Kind::Reply, "a"), step(Kind::Step, "b"), step(Kind::Failed, "c"), step(Kind::Reply, "d")];
        folded(&mut turn, 65., &mut out);
        assert_eq!(out.len(), 2);
        assert!(out[0].contains("Worked for 1m 05s</span><span>2 steps</span><span>1 failed") && out[1] == "d");
        let mut turn = vec![step(Kind::Step, "b")];
        folded(&mut turn, 0., &mut out);
        assert!(out[2].contains(" open>") && out[2].contains("1 step<") && turn.is_empty());
    }

    #[test]
    fn code_is_named_and_links_into_the_project_keep_only_their_words() {
        let html = markdown("```rust\nlet a = \"<b>\";\n```\n[file](src/main.rs) and [site](https://example.com)");
        assert!(html.contains("<div class=\"lang\">rust</div><pre><code>let a = &quot;&lt;b&gt;&quot;;"), "{html}");
        assert!(html.contains("<p>file and <a href=\"https://example.com\">site</a>"), "{html}");
    }

    #[test]
    fn raw_html_and_active_links_do_not_execute() {
        for text in [
            "<script>alert(1)</script>",
            "<a onmouseover=x>raw</a>",
            "[x](javascript:alert)",
            "![x](data:text/html,foo)",
            "[t](fIle:///tmp/log)",
            "[k](java&#x73;cript:active)",
        ] {
            let html = markdown(text);
            assert!(
                !html.contains("<script")
                    && !html.contains("href=\"javascript")
                    && !html.contains("<a on")
                    && !html.contains("src=\"data:")
                    && !html.contains("href=\"fIle:")
            );
        }
        assert!(markdown("[x](https://example.com/)").contains("href=\"https://example.com/\""));
        assert!(markdown("| x | y |\n|---|---|\n| a | ~~b~~ |").contains("<s>b</s>"));
    }
}
