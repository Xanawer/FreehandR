//! Self-contained HTML exports use the same journal as resume. Treat model text and terminal output as data.
use super::{timeline_and_pictures, OutputReader};
use crate::runtime::{agent::VERSION, images::image_mime};
use crate::util::{self, commas, s, splitlines, truthy};
use crate::{pyjson, render, session};
use base64::{engine::general_purpose::STANDARD, Engine};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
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

fn safe_url(value: &str, image: bool) -> bool {
    let Some((prefix, _)) = value.split_once(':') else { return true };
    if prefix.contains(['/', '?', '#']) {
        return true;
    }
    let scheme = prefix.chars().filter(|c| !c.is_whitespace() && !c.is_control()).collect::<String>().to_lowercase();
    matches!(scheme.as_str(), "http" | "https")
        || (!image && matches!(scheme.as_str(), "mailto" | "tel"))
        || (image
            && [
                "data:image/png;base64,",
                "data:image/jpeg;base64,",
                "data:image/gif;base64,",
                "data:image/webp;base64,",
            ]
            .iter()
            .any(|p| value.starts_with(p)))
}

fn markdown(text: &str) -> String {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let events = Parser::new_ext(text, options).map(|mut event| {
        match &mut event {
            Event::Start(Tag::HtmlBlock) => return Event::Start(Tag::Paragraph),
            Event::End(TagEnd::HtmlBlock) => return Event::End(TagEnd::Paragraph),
            Event::Html(data) | Event::InlineHtml(data) => return Event::Text(data.clone()),
            Event::Start(Tag::Link { dest_url, .. }) if !safe_url(dest_url, false) => *dest_url = "".into(),
            Event::Start(Tag::Image { dest_url, .. }) if !safe_url(dest_url, true) => *dest_url = "".into(),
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

fn tool(ok: bool, name: &str, arg: &str, side: &str, body: &str) -> String {
    let (arg, side) = (escape(arg), escape(side));
    let class = if ok { "" } else { "bad" };
    format!(
        "<div class=\"entry\"><details class=\"tool {class}\"><summary><span class=\"dot\">●</span>\
        <span class=\"name\">{name}</span><span class=\"arg\">{arg}</span>\
        <span class=\"side\">{side}</span></summary><div class=\"body\">{body}</div></details></div>"
    )
}

fn arg<'a>(entry: &'a Value, key: &str) -> &'a str {
    let args = &entry["args"];
    args[key].as_str().filter(|v| !v.is_empty()).unwrap_or_else(|| s(args, "_truncated"))
}

fn bash(outputs: &OutputReader, e: &Value) -> String {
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
    if !r["duration_s"].is_null() {
        side += &format!(" · {}s", pyjson::dumps(&r["duration_s"]));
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
    tool(ok, "Bash", splitlines(command).next().unwrap_or(""), &side, &body)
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

fn patch(cwd: &Path, e: &Value) -> String {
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
    tool(ok, "Edit", &paths, &format!("+{adds} −{dels}"), &body)
}

fn stats(meta: &Value) -> String {
    if !truthy(Some(meta)) {
        return String::new();
    }
    let count = |key: &str| meta[key].as_u64().unwrap_or(0);
    let input = count("input_tokens");
    let cache =
        if input == 0 { "–".into() } else { format!("{:.0}%", 100. * count("cached_tokens") as f64 / input as f64) };
    let plan = meta["auth"] == "chatgpt";
    let price = if meta["cost_known"] == false {
        "unknown".into()
    } else {
        format!("{}{:.2}", if plan { "≈$" } else { "$" }, meta["cost_usd"].as_f64().unwrap_or(0.0))
    };
    [
        ("Model calls", count("model_calls").to_string()),
        ("Tool calls", count("tool_calls").to_string()),
        ("Input tokens", commas(input)),
        ("Cached", cache),
        ("Output tokens", commas(count("output_tokens"))),
        (if plan { "Cost at API prices" } else { "Cost" }, price),
        ("Context edits", count("transcript_edits").to_string()),
    ]
    .into_iter()
    .map(|(k, v)| format!("<div class=\"stat\"><b>{v}</b>{k}</div>"))
    .collect()
}

fn note(text: &str) -> String {
    format!("<div class=\"note\">{}</div>", escape(text))
}

pub fn export_html(dir: &Path) -> String {
    let info = session::info(dir);
    let cfg = util::read_json(&dir.join("config.json")).unwrap_or_default();
    let id = escape(&dir.file_name().unwrap_or_default().to_string_lossy());
    let title = info.as_ref().map(|s| &s.title).filter(|t| !t.is_empty()).map_or_else(|| id.clone(), |t| escape(t));
    let cwd = PathBuf::from(info.as_ref().and_then(|s| s.cwd()).unwrap_or_default());
    let started = info.as_ref().and_then(|s| s.data.get("created")).and_then(Value::as_str).unwrap_or("");
    let started = escape(&util::clip(&started.replace('T', " "), 16));
    let (events, mut images) = timeline_and_pictures(dir);
    let outputs = OutputReader::new(dir);
    let canonical_cwd = cwd.is_absolute().then(|| cwd.canonicalize().ok()).flatten();
    let mut entries = Vec::with_capacity(events.len());
    for e in events {
        let text = s(&e, "text");
        let item = match s(&e, "kind") {
            "user" => {
                let label = if e["queued"] == true { "You · sent while the model worked" } else { "You" };
                let pics: String = images.next().into_iter().flatten().filter_map(|p| image(&p)).collect();
                format!(
                    "<div class=\"entry\"><div class=\"label\">{label}</div>\
                    <div class=\"you\">{}</div>{pics}</div>",
                    escape(text)
                )
            }
            "shared" => format!(
                "<div class=\"entry\"><div class=\"label\">You · shared output</div>\
                <pre class=\"out\">{}</pre></div>",
                escape(text)
            ),
            "assistant" => format!("<div class=\"entry reply\">{}</div>", markdown(text)),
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
                tool(ok, "View", &relative(&cwd, path), "", &pic)
            }
            "finish" => {
                let cut = if e["partial"] == true {
                    "<p class=\"note\">… the rest of this reply was not kept in the log</p>"
                } else {
                    ""
                };
                format!("<div class=\"entry done reply\">{}{cut}</div>", markdown(s(&e, "summary")))
            }
            "edit" if truthy(e.get("viewed")) => {
                let viewed = e["viewed"].as_array().map(Vec::as_slice).unwrap_or_default();
                tool(true, "View", &render::viewed_note(viewed), "", "")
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
        entries.push(item);
    }
    let stats = info.map(|s| stats(&Value::Object(s.meta))).unwrap_or_default();
    let model = escape(s(&cfg, "model"));
    let effort = escape(s(&cfg, "reasoning_effort"));
    let path = escape(&cwd.to_string_lossy());
    let date = util::strftime_local("%Y-%m-%d %H:%M");
    let body = entries.join("\n");
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
        <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
        <title>{title} · Freehand</title><style>{CSS}</style></head><body><main>\
        <header><h1>{title}</h1><div class=\"meta\">{model} · {effort} · {path} · started {started}</div></header>\
        <div class=\"stats\">{stats}</div>{body}\
        <footer>Exported from Freehand {VERSION} on {date} · session {id}</footer></main></body></html>\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
