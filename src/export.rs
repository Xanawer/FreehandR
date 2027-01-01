//! Replay a session from the journal, even after the model has shortened its own transcript.
mod html;
use crate::util::{self, s, truthy};
use crate::{pyjson, session};
pub use html::{export_html, stored_images};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub fn journal(dir: &Path) -> Vec<Value> {
    use std::io::{BufRead, BufReader};
    let Ok(f) = fs::File::open(dir.join("log/journal.jsonl")) else {
        return Vec::new();
    };
    let mut reader = BufReader::with_capacity(64 * 1024, f);
    let mut line = Vec::with_capacity(1024);
    let mut out = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if let Ok(v @ Value::Object(_)) = serde_json::from_slice(&line) {
                    out.push(v);
                }
            }
        }
    }
    out
}

/// Rewind counts only messages that started turns. Keep the original records on disk for tracing.
pub(crate) fn active_events(dir: &Path) -> Vec<Value> {
    active(dir, |ev| ev)
}

fn active<T>(dir: &Path, mut map: impl FnMut(Value) -> T) -> Vec<T> {
    let mut events = Vec::new();
    let mut starts = Vec::new();
    for ev in journal(dir) {
        match s(&ev, "kind") {
            "rewind" => {
                let users = ev["users"].as_u64().unwrap_or(0) as usize;
                if let Some(&index) = starts.get(users) {
                    events.truncate(index);
                    starts.truncate(users);
                }
                // Also close any unpaired call before the edit, even when no turns were removed.
            }
            "user" if !truthy(ev.get("queued")) && !truthy(ev.get("context_only")) => starts.push(events.len()),
            _ => {}
        }
        events.push(map(ev));
    }
    events
}

/// Single-pass journal read returning both active events and per-user-message stored picture lists.
pub(crate) fn active_events_and_pictures(dir: &Path) -> (Vec<Value>, Vec<Vec<PathBuf>>) {
    active_page(dir, journal(dir), 0, 0)
}

/// The same for a part of the journal that `first` turns and `images` attached images come before.
pub(crate) fn active_page(
    dir: &Path,
    journal: Vec<Value>,
    first: usize,
    images: usize,
) -> (Vec<Value>, Vec<Vec<PathBuf>>) {
    // By number, before any rewind: a missing file must not put another message's attachment in its place.
    let number = |p: PathBuf| Some((p.file_stem()?.to_str()?.parse::<usize>().ok()?, p));
    let mut files: HashMap<usize, PathBuf> = stored_images(dir).into_iter().filter_map(number).collect();
    let has_images = !files.is_empty();
    let mut next = images + 1;
    let mut events = Vec::new();
    let mut pics: Vec<Option<Vec<PathBuf>>> = Vec::new();
    let mut starts = Vec::new();
    for ev in journal {
        match s(&ev, "kind") {
            "rewind" => {
                let users = (ev["users"].as_u64().unwrap_or(0) as usize).saturating_sub(first);
                if let Some(&index) = starts.get(users) {
                    events.truncate(index);
                    if has_images {
                        pics.truncate(index);
                    }
                    starts.truncate(users);
                }
            }
            "user" if !truthy(ev.get("queued")) && !truthy(ev.get("context_only")) => starts.push(events.len()),
            _ => {}
        }
        if has_images {
            let n = if ev["kind"] == "user" { ev["images"].as_u64().unwrap_or_default() as usize } else { 0 };
            let own = ev["kind"] == "user" && !truthy(ev.get("context_only"));
            let p = own.then(|| (next..next + n).filter_map(|i| files.remove(&i)).collect());
            next += n;
            pics.push(p);
        }
        events.push(ev);
    }
    (events, pics.into_iter().flatten().collect())
}

/// Lightweight active user/assistant text strings for full-text search without reading images,
/// tool outputs, or parsing non-message journal lines.
pub(crate) fn active_text_messages(dir: &Path) -> Vec<String> {
    use std::io::{BufRead, BufReader};
    let Ok(f) = fs::File::open(dir.join("log/journal.jsonl")) else {
        return Vec::new();
    };
    let mut reader = BufReader::with_capacity(64 * 1024, f);
    let mut line = Vec::with_capacity(1024);
    let mut texts: Vec<Option<String>> = Vec::new();
    let mut starts: Vec<usize> = Vec::new();
    let mut known: Option<Known> = None;
    let has = |hay: &[u8], pat: &[u8]| hay.windows(pat.len()).any(|w| w == pat);
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let interesting = has(&line, b"\"kind\":\"user\"")
                    || has(&line, b"\"kind\": \"user\"")
                    || has(&line, b"\"kind\":\"assistant\"")
                    || has(&line, b"\"kind\": \"assistant\"")
                    || has(&line, b"\"kind\":\"rewind\"")
                    || has(&line, b"\"kind\": \"rewind\"");
                if !interesting {
                    continue;
                }
                let Ok(ev @ Value::Object(_)) = serde_json::from_slice(&line) else { continue };
                match s(&ev, "kind") {
                    "rewind" => {
                        let users = ev["users"].as_u64().unwrap_or(0) as usize;
                        if let Some(&index) = starts.get(users) {
                            texts.truncate(index);
                            starts.truncate(users);
                        }
                    }
                    "user" if !truthy(ev.get("context_only")) => {
                        if !truthy(ev.get("queued")) {
                            starts.push(texts.len());
                        }
                        texts.push(Some(session::user_text(s(&ev, "text")).to_owned()));
                    }
                    "assistant" => {
                        let text = s(&ev, "text");
                        let cut = text.len() >= OLD_TEXT_CUT
                            && text.len() <= OLD_TEXT_CUT * 4
                            && text.chars().count() == OLD_TEXT_CUT;
                        let whole = cut
                            .then(|| known.get_or_insert_with(|| known_calls(dir)).get(&format!("text:{text}")))
                            .flatten()
                            .and_then(Value::as_str);
                        texts.push(Some(whole.unwrap_or(text).to_owned()));
                    }
                    _ => {}
                }
            }
        }
    }
    texts.into_iter().flatten().collect()
}

/// Lightweight active user/assistant messages without reading tool outputs or full transcripts.
pub(crate) fn active_messages(dir: &Path) -> Vec<Value> {
    let (events, pics) = active_events_and_pictures(dir);
    let mut pictures = pics.into_iter();
    let mut known = None;
    let mut out = Vec::new();
    for ev in events {
        match s(&ev, "kind") {
            "user" if !truthy(ev.get("context_only")) => {
                let mut item = json!({
                    "type": "user",
                    "kind": "user",
                    "text": session::user_text(s(&ev, "text")),
                    "queued": truthy(ev.get("queued")),
                    "ts": ev["ts"],
                });
                let images = ev["images"].as_u64().unwrap_or(0);
                if images > 0 {
                    item["images"] = json!(images);
                }
                if let Some(files) = pictures.next() {
                    let names: Vec<_> = files
                        .into_iter()
                        .filter_map(|p| p.file_name().map(|n| Value::String(n.to_string_lossy().into_owned())))
                        .collect();
                    if !names.is_empty() {
                        item["pictures"] = Value::Array(names);
                    }
                }
                out.push(item);
            }
            "assistant" => {
                let text = s(&ev, "text");
                let cut = text.len() >= OLD_TEXT_CUT
                    && text.len() <= OLD_TEXT_CUT * 4
                    && text.chars().count() == OLD_TEXT_CUT;
                let whole = cut
                    .then(|| known.get_or_insert_with(|| known_calls(dir)).get(&format!("text:{text}")))
                    .flatten()
                    .and_then(Value::as_str);
                out.push(
                    json!({"type": "assistant", "kind": "assistant", "text": whole.unwrap_or(text), "ts": ev["ts"]}),
                );
            }
            _ => {}
        }
    }
    out
}

const OLD_TEXT_CUT: usize = 4000;
type Known = HashMap<String, Value>;

fn known_calls(dir: &Path) -> Known {
    let mut known = Known::new();
    let Ok(data) = util::read_json(&dir.join("transcript.json")) else { return known };
    let Some(items) = data.get("items").unwrap_or(&data).as_array() else { return known };
    for it in items {
        if it["role"] == "assistant" {
            if let Some(parts) = it["content"].as_array() {
                let text: String = parts.iter().map(|part| s(part, "text")).collect();
                if text.chars().nth(OLD_TEXT_CUT).is_some() {
                    known.insert(format!("text:{}", util::clip(&text, OLD_TEXT_CUT)), Value::String(text));
                }
            }
        }
        if let Some(raw) = it["arguments"].as_str() {
            if let Ok(args @ Value::Object(_)) = serde_json::from_str::<Value>(raw) {
                known.insert(util::clip(&pyjson::dumps(&args), 3000), args);
            }
        }
    }
    known
}

/// Before 0.1, the journal cut JSON mid-string. Try the transcript, then back off an incomplete escape.
fn arguments(raw: &str, dir: &Path, known: &mut Option<Known>) -> Value {
    static FIELD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^\{"(\w+)": ""#).unwrap());
    if raw.is_empty() {
        return json!({});
    }
    if let Ok(args) = serde_json::from_str::<Value>(raw) {
        return if args.is_object() { args } else { json!({}) };
    }
    if raw.len() >= 3000 {
        if let Some(args) = known.get_or_insert_with(|| known_calls(dir)).get(raw).filter(|v| v.is_object()) {
            return args.clone();
        }
    }
    if let Some(m) = FIELD.captures(raw) {
        let key = &m[1];
        let mut body = &raw[m.get(0).unwrap().end()..];
        for _ in 0..8 {
            if let Ok(value) = serde_json::from_str::<String>(&format!("\"{body}\"")) {
                return json!({(key):value,"_partial":true});
            }
            let Some((i, _)) = body.char_indices().next_back() else { break };
            body = &body[..i];
        }
    }
    json!({"_truncated":raw})
}

pub(crate) fn timeline_from(dir: &Path, events: Vec<Value>) -> Vec<Value> {
    let mut out = vec![];
    let mut pending: Option<Value> = None;
    let mut known = None;
    for ev in events {
        let kind = s(&ev, "kind");
        if matches!(kind, "user" | "interrupt" | "assistant" | "rewind" | "tool_call") {
            if let Some(mut item) = pending.take() {
                if kind != "tool_call" {
                    item["stopped"] = json!(kind == "interrupt")
                }
                out.push(item);
            }
        }
        let text = s(&ev, "text");
        let ts = &ev["ts"];
        let item = match kind {
            "user" if truthy(ev.get("context_only")) => json!({"kind":"shared","text":text}),
            "user" => json!({"kind":"user","text":session::user_text(text),"queued":truthy(ev.get("queued")),
                "images":ev["images"].as_u64().unwrap_or(0),"ts":ts}),
            "assistant" => {
                let cut = text.len() >= OLD_TEXT_CUT
                    && text.len() <= OLD_TEXT_CUT * 4
                    && text.chars().count() == OLD_TEXT_CUT;
                let whole = cut
                    .then(|| known.get_or_insert_with(|| known_calls(dir)).get(&format!("text:{text}")))
                    .flatten()
                    .and_then(Value::as_str);
                json!({"kind":kind,"text":whole.unwrap_or(text),"partial":cut && whole.is_none(),"ts":ts,
                    "turn":ev["turn"]})
            }
            "tool_call" => {
                let raw = s(&ev, "args");
                let args = arguments(raw, dir, &mut known);
                if ev["tool"] == "finish" {
                    json!({"kind":"finish","summary":s(&args,"summary"),"partial":truthy(args.get("_partial")),"ts":ts})
                } else {
                    pending = Some(json!({"kind":ev["tool"],"args":args,"result":null,"called":ts}));
                    continue;
                }
            }
            "tool_result" if pending.as_ref().is_some_and(|p| p["kind"] == ev["tool"]) => {
                let mut item = pending.take().unwrap();
                item["result"] = ev;
                item
            }
            "transcript_edit" => json!({"kind":"edit","you":ev["when"]=="between turns","before":ev["items_before"],
                "after":ev["items_after"],"tokens_before":ev["tokens_before"],"tokens_after_est":ev["tokens_after_est"],
                "images_before":ev["images_before"],"images_after":ev["images_after"],"viewed":ev["viewed"]}),
            "compaction" | "compaction_failed" => json!({"kind":kind,"tokens_before":ev["tokens_before"],
                "estimated_tokens_after":ev["estimated_tokens_after"],"error":ev["error"],"archive":ev["archive"]}),
            "interrupt" | "turn_resume" => json!({"kind":kind,"ts":ts}),
            "reasoning" => json!({"kind":kind,"text":text,"ts":ts}),
            "changes" => json!({"kind":kind,"files":ev["files"].as_array().cloned().unwrap_or_default(),
                "commit":ev["commit"],"to":ev["to"]}),
            "refusal" => json!({"kind":kind,"details":ev["details"]}),
            "turn_end" => json!({"kind":kind,"status":ev["status"],"summary":s(&ev,"summary"),"ts":ts,
                "turn":ev["turn"]}),
            "model_call" => json!({"kind":"step","model":ev["model"],"input_tokens":ev["input_tokens"],
                "cached_tokens":ev["cached_tokens"],"output_tokens":ev["output_tokens"]}),
            _ => continue,
        };
        out.push(item);
    }
    out.extend(pending);
    out
}

pub fn timeline(dir: &Path) -> Vec<Value> {
    timeline_from(dir, active_events(dir))
}

pub(crate) fn timeline_and_pictures(dir: &Path) -> (Vec<Value>, std::vec::IntoIter<Vec<PathBuf>>) {
    let (events, pics) = active_events_and_pictures(dir);
    (timeline_from(dir, events), pics.into_iter())
}

/// Canonicalizes `dir/log/outputs` once so replaying many bash commands avoids 2× `realpath` per command.
pub(crate) struct OutputReader {
    outputs: Option<PathBuf>,
}

impl OutputReader {
    pub(crate) fn new(dir: &Path) -> Self {
        let outputs = dir.join("log/outputs");
        let ok =
            outputs.canonicalize().ok().zip(dir.canonicalize().ok()).is_some_and(|(o, d)| o == d.join("log/outputs"));
        Self { outputs: ok.then_some(outputs) }
    }

    pub(crate) fn read(&self, path: &str, command: Option<&str>) -> Option<String> {
        self.read_inner(path, command, None).map(|(s, _)| s)
    }

    /// Bounded read for callers that clip long command outputs to a head/tail window.
    /// Avoids reading multi-MB files whole into RAM when only the edges are kept.
    pub(crate) fn read_clipped(&self, path: &str, command: Option<&str>, max_edge_bytes: usize) -> Option<String> {
        self.read_inner(path, command, Some((max_edge_bytes.saturating_mul(2), max_edge_bytes))).map(|(s, _)| s)
    }

    fn read_inner(
        &self,
        path: &str,
        command: Option<&str>,
        clip_limits: Option<(usize, usize)>,
    ) -> Option<(String, bool)> {
        use std::io::{Read, Seek, SeekFrom};
        let outputs = self.outputs.as_ref()?;
        let path = Path::new(path);
        if !path.parent()?.ends_with("log/outputs") {
            return None;
        }
        let local = outputs.join(path.file_name()?);
        let meta = local.symlink_metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        let file_len = meta.len();
        let header_hint = command.map_or(0, |c| (2 + c.len() + 1).min(65_536));
        let clipped_edge = clip_limits.and_then(|(min_body_bytes, edge)| {
            let threshold = (header_hint as u64)
                .saturating_add(min_body_bytes.max(edge.saturating_mul(2)) as u64)
                .saturating_add(4096);
            (file_len > threshold).then_some(edge)
        });
        let (data, clipped) = if let Some(edge) = clipped_edge {
            let mut f = fs::File::open(&local).ok()?;
            let mut head = vec![0u8; header_hint + edge];
            f.read_exact(&mut head).ok()?;
            // Trim an incomplete trailing UTF-8 codepoint at the head cut boundary.
            let mut head_end = head.len();
            if head_end > 0 {
                let mut back = 0usize;
                while back < 3 && head_end > back && (head[head_end - 1 - back] & 0xc0) == 0x80 {
                    back += 1;
                }
                if head_end > back {
                    let lead = head[head_end - 1 - back];
                    let expected = match lead {
                        0x00..=0x7f => 1,
                        0xc0..=0xdf => 2,
                        0xe0..=0xef => 3,
                        0xf0..=0xf7 => 4,
                        _ => 1,
                    };
                    if back + 1 < expected {
                        head_end -= back + 1;
                    }
                }
            }
            let head_kept = &head[..head_end];
            f.seek(SeekFrom::End(-(edge as i64))).ok()?;
            let mut tail = Vec::with_capacity(edge);
            f.read_to_end(&mut tail).ok()?;
            // Align tail to a line boundary only when non-newline content follows that newline,
            // otherwise align to a UTF-8 char boundary so long single-line outputs ending in `\n\n` keep their tail.
            let tail_skip = match tail.iter().position(|&b| b == b'\n') {
                Some(nl) if tail[nl + 1..].iter().any(|&b| b != b'\n' && b != b'\r') => nl + 1,
                _ => tail.iter().take(3).take_while(|&&b| (b & 0xc0) == 0x80).count(),
            };
            let tail_kept = &tail[tail_skip..];
            let mut joined = Vec::with_capacity(head_kept.len() + tail_kept.len() + 64);
            joined.extend_from_slice(head_kept);
            if !joined.ends_with(b"\n") {
                joined.push(b'\n');
            }
            let omitted = file_len.saturating_sub((head_kept.len() + tail_kept.len()) as u64);
            joined.extend_from_slice(format!("… ({omitted} bytes omitted) …\n").as_bytes());
            joined.extend_from_slice(tail_kept);
            (joined, true)
        } else {
            (fs::read(&local).ok()?, false)
        };
        let body = if data.contains(&b'\r') {
            String::from_utf8_lossy(&data).replace("\r\n", "\n").replace('\r', "\n")
        } else {
            match String::from_utf8(data) {
                Ok(s) => s,
                Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
            }
        };
        let strip_len = command
            .and_then(|cmd| {
                body.strip_prefix("$ ")
                    .and_then(|after| after.strip_prefix(cmd))
                    .and_then(|after| after.strip_prefix('\n'))
                    .map(|_| 2 + cmd.len() + 1)
            })
            .or_else(|| body.find('\n').map(|i| i + 1))
            .unwrap_or(0);
        if strip_len > 0 {
            Some((body[strip_len..].to_owned(), clipped))
        } else {
            Some((body, clipped))
        }
    }

    pub(crate) fn bash_output(&self, item: &Value) -> String {
        self.read(s(&item["result"], "output"), item["args"]["command"].as_str()).unwrap_or_default()
    }

    pub(crate) fn bash_output_clipped(&self, item: &Value, max_edge_bytes: usize) -> String {
        self.read_clipped(s(&item["result"], "output"), item["args"]["command"].as_str(), max_edge_bytes)
            .unwrap_or_default()
    }

    pub(crate) fn bash_output_clipped_flag(
        &self,
        item: &Value,
        min_body_bytes: usize,
        max_edge_bytes: usize,
    ) -> (String, bool) {
        self.read_inner(
            s(&item["result"], "output"),
            item["args"]["command"].as_str(),
            Some((min_body_bytes, max_edge_bytes)),
        )
        .unwrap_or_default()
    }
}

/// A copied journal still points at its old absolute paths. Only use the filename in this session's output
/// directory. Journal entries must never give a browser or an export arbitrary read access to the host.
pub(crate) fn output(dir: &Path, path: &str, command: Option<&str>) -> Option<String> {
    OutputReader::new(dir).read(path, command)
}

pub fn bash_output(dir: &Path, item: &Value) -> String {
    output(dir, s(&item["result"], "output"), item["args"]["command"].as_str()).unwrap_or_default()
}

/// Find the original message even if an edit moved it or removed the note preceding it.
pub fn cut_point(items: &[Value], record: Option<&Value>, text: &str, nth: usize) -> Option<usize> {
    let snippet = util::clip(text.trim(), 200);
    if snippet.is_empty() {
        return None;
    }
    let found: Vec<_> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            if item["role"] != "user" {
                return false;
            }
            let content = &item["content"];
            if let Some(text) = content.as_str() {
                return text.contains(&snippet);
            }
            content.as_array().is_some_and(|parts| {
                parts
                    .iter()
                    .filter(|p| p.is_object())
                    .map(|p| s(p, "text"))
                    .collect::<Vec<_>>()
                    .join(" ")
                    .contains(&snippet)
            })
        })
        .map(|(i, _)| i)
        .collect();
    if let Some(at) = record.and_then(|r| r["items"].as_u64()).map(|n| n as usize) {
        if found.iter().any(|&i| (at..=at.saturating_add(2)).contains(&i)) {
            return Some(at);
        }
    }
    found.get(nth).or_else(|| found.last()).copied()
}

pub fn replies(dir: &Path) -> Vec<String> {
    timeline(dir)
        .iter()
        .filter_map(|e| match s(e, "kind") {
            "assistant" => Some(s(e, "text")),
            "finish" => Some(s(e, "summary")),
            _ => None,
        })
        .filter(|t| !t.trim().is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pyjson;
    use serde_json::json;

    #[test]
    fn clipped_output_reader_preserves_head_and_tail_for_large_files() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("log/outputs");
        std::fs::create_dir_all(&out_dir).unwrap();
        let p = out_dir.join("0001.txt");
        let mut content = String::from("$ big_cmd\n");
        for i in 0..2000 {
            content.push_str(&format!("row-{i:04}: payload-data-0123456789\n"));
        }
        std::fs::write(&p, &content).unwrap();
        let reader = OutputReader::new(dir.path());
        let clipped = reader.read_clipped(p.to_str().unwrap(), Some("big_cmd"), 512).unwrap();
        assert!(clipped.starts_with("row-0000:"), "got: {}", &clipped[..40.min(clipped.len())]);
        assert!(clipped.contains("bytes omitted"), "missing omission marker");
        assert!(clipped.ends_with("row-1999: payload-data-0123456789\n"));
        assert!(clipped.len() < 2048);
        let small = reader.read_clipped(p.to_str().unwrap(), Some("big_cmd"), 200_000).unwrap();
        assert_eq!(small, content.split_once('\n').unwrap().1);

        // Long single-line UTF-8 output ending in '\n' or '\n\n' must keep its tail with zero replacement chars.
        for suffix in ["END_MARKER\n", "END_MARKER\n\n"] {
            let p2 = out_dir.join("0002.txt");
            let single = format!("$ utf8_cmd\n{}{suffix}", "界😀".repeat(2000));
            std::fs::write(&p2, &single).unwrap();
            let clipped2 = reader.read_clipped(p2.to_str().unwrap(), Some("utf8_cmd"), 257).unwrap();
            assert!(clipped2.ends_with(suffix), "lost single-line tail ({suffix:?}): {clipped2:?}");
            assert!(!clipped2.contains('\u{fffd}'), "UTF-8 boundary split produced replacement char");
            let marker_start = clipped2.find("… (").unwrap() + "… (".len();
            let marker_end = clipped2[marker_start..].find(" bytes omitted)").unwrap() + marker_start;
            let reported_omitted: usize = clipped2[marker_start..marker_end].parse().unwrap();
            let kept_bytes = clipped2.find("\n… (").unwrap()
                + ("$ utf8_cmd\n".len())
                + (clipped2.len() - (clipped2.find(" bytes omitted) …\n").unwrap() + " bytes omitted) …\n".len()));
            assert_eq!(reported_omitted, single.len() - kept_bytes);
        }
    }

    #[test]
    fn active_text_messages_matches_active_messages_on_rewinds_and_tools() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("log")).unwrap();
        let rows = [
            json!({"kind":"user","text":"first"}),
            json!({"kind":"tool_call","tool":"bash","args":"{\"command\":\"ls\"}"}),
            json!({"kind":"tool_result","tool":"bash","output":"x"}),
            json!({"kind":"assistant","text":"reply one"}),
            json!({"kind":"user","text":"erased"}),
            json!({"kind":"assistant","text":"erased reply"}),
            json!({"kind":"rewind","users":1}),
            json!({"kind":"user","context_only":true,"text":"hidden"}),
            json!({"kind":"assistant","text":"final answer"}),
        ];
        let text = rows.iter().map(|r| pyjson::to_string(r, pyjson::UNICODE)).collect::<Vec<_>>().join("\n");
        std::fs::write(dir.path().join("log/journal.jsonl"), text).unwrap();
        let got = active_text_messages(dir.path());
        assert_eq!(got, vec!["first", "reply one", "final answer"]);
    }
}
