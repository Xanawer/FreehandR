//! A lossless record of what the model was sent and what came back, cheap enough to keep for every call.
//!
//! The trace lives outside every directory the model reads or edits (`trace_dir`): it holds the context the model
//! removed. Two files, the same as the Python Freehand writes:
//!
//!   blobs.jsonl      every distinct JSON value once, keyed by the sha256 of its JSON: {"h": ..., "v": ...}
//!   requests.jsonl   per attempt to call the model a request line and then its outcome; per context edit the hashes
//!                    it removed and added; notes such as a streamed reasoning summary.
//!
//! A request is its frame (everything but the item list) with the item list put back under `key`; the list is the
//! first `keep` items of the previous request's list followed by `add`. `sha` is the sha256 of Python's
//! `json.dumps(request)`, so a rebuilt request can be checked.

use crate::pyjson::{self, COMPACT};
use crate::util::{self, round};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};

pub const HOLE: &str = "<items>";

/// Where the trace of a run rooted at `root` goes: beside it, never inside. A Freehand session
/// ($FREEHAND_HOME/sessions/<id>) uses $FREEHAND_HOME/trace/<id>; anything else a hidden sibling, .<name>.trace.
pub fn trace_dir(root: &Path) -> PathBuf {
    let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let parent = root.parent().unwrap_or_else(|| Path::new("/"));
    if parent.file_name().map(|n| n == "sessions").unwrap_or(false) {
        return parent.parent().unwrap_or(parent).join("trace").join(name);
    }
    parent.join(format!(".{name}.trace"))
}

fn sha(text: &str) -> String {
    util::sha_hex(text.as_bytes())
}

/// `items` with a prompt-cache breakpoint on the last content block of each item in `points`.
pub fn mark_cache_points(items: &[Value], points: &[usize]) -> Vec<Value> {
    let mut out = items.to_vec();
    mark_cache_points_in_place(&mut out, points);
    out
}

pub fn mark_cache_points_in_place(items: &mut [Value], points: &[usize]) {
    for &i in points {
        if let Some(item) = items.get_mut(i) {
            mark(item);
        }
    }
}

fn mark_cloned(item: &Value) -> Value {
    let mut out = item.clone();
    mark(&mut out);
    out
}

fn mark(item: &mut Value) {
    if let Some(Value::Array(content)) = item.get_mut("content") {
        if let Some(Value::Object(last)) = content.last_mut() {
            last.insert("cache_control".into(), json!({"type": "ephemeral"}));
        }
    }
}

fn marked(record: &Value, i: usize) -> bool {
    record
        .get("cache_points")
        .and_then(Value::as_array)
        .is_some_and(|points| points.iter().any(|p| p.as_u64() == Some(i as u64)))
}

fn ts() -> Value {
    util::float(round(util::now(), 3))
}

struct ReqPrefix {
    frame_h: String,
    key: String,
    suffix: String,
    /// `states[k]` is `(Sha256, bytes)` after hashing `frame_prefix` and unmarked `items[0..k]`.
    states: Vec<(Sha256, usize)>,
}

pub struct Trace {
    dir: PathBuf,
    blobs: PathBuf,
    requests: PathBuf,
    loaded: bool,
    seen: HashSet<String>,
    n: i64,
    last: Vec<String>,
    req_prefix: Option<ReqPrefix>,
}

fn lines(path: &Path) -> Vec<Value> {
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return vec![],
    };
    std::io::BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str(&l).ok()) // a line cut by a crash mid-write is skipped
        .collect()
}

fn hashes(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

impl Trace {
    pub fn new(dir: &Path) -> Trace {
        let _ = std::fs::create_dir_all(dir);
        let blobs = dir.join("blobs.jsonl");
        let requests = dir.join("requests.jsonl");
        Trace {
            dir: dir.to_path_buf(),
            blobs,
            requests,
            loaded: false,
            seen: HashSet::new(),
            n: 0,
            last: Vec::new(),
            req_prefix: None,
        }
    }

    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        if let Ok(f) = std::fs::File::open(&self.blobs) {
            let mut reader = std::io::BufReader::with_capacity(64 * 1024, f);
            let mut head = [0u8; 80];
            let mut head_len = 0usize;
            let mut line_len = 0usize;
            let mut last_byte = 0u8;
            let mut prev_byte = 0u8;
            loop {
                let buf = match reader.fill_buf() {
                    Ok([]) | Err(_) => break,
                    Ok(b) => b,
                };
                let mut pos = 0usize;
                while pos < buf.len() {
                    let nl = buf[pos..].iter().position(|&b| b == b'\n');
                    let chunk = match nl {
                        Some(rel) => &buf[pos..pos + rel],
                        None => &buf[pos..],
                    };
                    if head_len < head.len() && !chunk.is_empty() {
                        let take = (head.len() - head_len).min(chunk.len());
                        head[head_len..head_len + take].copy_from_slice(&chunk[..take]);
                        head_len += take;
                    }
                    if let Some(&b) = chunk.last() {
                        prev_byte = if chunk.len() >= 2 { chunk[chunk.len() - 2] } else { last_byte };
                        last_byte = b;
                    }
                    line_len += chunk.len();
                    if let Some(rel) = nl {
                        let (eff_len, end_b) = if line_len > 0 && last_byte == b'\r' {
                            (line_len - 1, prev_byte)
                        } else {
                            (line_len, last_byte)
                        };
                        if eff_len >= 78
                            && head_len >= 76
                            && &head[..6] == b"{\"h\":\""
                            && &head[70..76] == b"\",\"v\":"
                            && end_b == b'}'
                            && head[6..70].iter().all(|b| b.is_ascii_hexdigit())
                        {
                            if let Ok(hash) = std::str::from_utf8(&head[6..70]) {
                                self.seen.insert(hash.to_owned());
                            }
                        }
                        head_len = 0;
                        line_len = 0;
                        last_byte = 0;
                        prev_byte = 0;
                        pos += rel + 1;
                    } else {
                        pos = buf.len();
                    }
                }
                let consumed = buf.len();
                reader.consume(consumed);
            }
            if line_len > 0 {
                let (eff_len, end_b) =
                    if last_byte == b'\r' { (line_len - 1, prev_byte) } else { (line_len, last_byte) };
                if eff_len >= 78
                    && head_len >= 76
                    && &head[..6] == b"{\"h\":\""
                    && &head[70..76] == b"\",\"v\":"
                    && end_b == b'}'
                    && head[6..70].iter().all(|b| b.is_ascii_hexdigit())
                {
                    if let Ok(hash) = std::str::from_utf8(&head[6..70]) {
                        self.seen.insert(hash.to_owned());
                    }
                }
            }
        }
        if let Ok(f) = std::fs::File::open(&self.requests) {
            let mut reader = std::io::BufReader::with_capacity(64 * 1024, f);
            let mut line = String::with_capacity(4096);
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if !line.contains("\"kind\":\"request\"") && !line.contains("\"kind\": \"request\"") {
                            continue;
                        }
                        if let Ok(rec) = serde_json::from_str::<Value>(&line) {
                            if rec.get("kind").and_then(Value::as_str) == Some("request") {
                                self.n = rec.get("n").and_then(Value::as_i64).unwrap_or(self.n);
                                let keep = rec.get("keep").and_then(Value::as_u64).unwrap_or(0) as usize;
                                self.last.truncate(keep);
                                self.last.extend(hashes(rec.get("add")));
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn put_buffered(&mut self, value: &Value, pending: &mut String) -> String {
        let (h, _) = pyjson::hash_value(value, COMPACT);
        if !self.seen.contains(&h) {
            pending.push_str("{\"h\":\"");
            pending.push_str(&h);
            pending.push_str("\",\"v\":");
            pyjson::push_to(pending, value, COMPACT);
            pending.push_str("}\n");
            self.seen.insert(h.clone());
        }
        h
    }

    fn flush_blobs(&self, pending: &str) {
        if !pending.is_empty() {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.blobs) {
                let _ = f.write_all(pending.as_bytes());
            }
        }
    }

    pub fn put(&mut self, value: &Value) -> String {
        self.ensure_loaded();
        let mut pending = String::new();
        let h = self.put_buffered(value, &mut pending);
        self.flush_blobs(&pending);
        h
    }

    /// Record a request about to be sent (its items unmarked, `cache_points` beside them); returns its number.
    pub fn request(&mut self, body: &Map<String, Value>, key: &str, turn: i64, cache_points: &[usize]) -> i64 {
        self.ensure_loaded();
        let items = body.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
        let mut pending = String::new();
        let hs: Vec<String> = items.iter().map(|it| self.put_buffered(it, &mut pending)).collect();
        let mut keep = 0;
        while keep < hs.len().min(self.last.len()) && hs[keep] == self.last[keep] {
            keep += 1;
        }
        let (frame_h, _) = pyjson::hash_object_with_hole(body, key, HOLE, COMPACT);
        let (req_sha, req_bytes) = self.hash_request_incremental(body, key, &frame_h, items, keep, cache_points);
        if !self.seen.contains(&frame_h) {
            pending.push_str("{\"h\":\"");
            pending.push_str(&frame_h);
            pending.push_str("\",\"v\":");
            pyjson::push_object_with_hole(&mut pending, body, key, HOLE, COMPACT);
            pending.push_str("}\n");
            self.seen.insert(frame_h.clone());
        }
        self.flush_blobs(&pending);
        self.n += 1;
        let mut rec = Map::new();
        rec.insert("n".into(), json!(self.n));
        rec.insert("kind".into(), json!("request"));
        rec.insert("ts".into(), ts());
        rec.insert("turn".into(), json!(turn));
        rec.insert("frame".into(), json!(frame_h));
        rec.insert("key".into(), json!(key));
        rec.insert("keep".into(), json!(keep));
        rec.insert("add".into(), json!(hs[keep..].to_vec()));
        rec.insert("items".into(), json!(hs.len()));
        rec.insert("sha".into(), json!(req_sha));
        rec.insert("bytes".into(), json!(req_bytes));
        if !cache_points.is_empty() {
            rec.insert("cache_points".into(), json!(cache_points));
        }
        self.write(Value::Object(rec));
        self.last = hs;
        self.n
    }

    fn hash_request_incremental(
        &mut self,
        body: &Map<String, Value>,
        key: &str,
        frame_h: &str,
        items: &[Value],
        keep: usize,
        cache_points: &[usize],
    ) -> (String, usize) {
        let same_frame = self.req_prefix.as_ref().is_some_and(|rp| rp.frame_h == frame_h && rp.key == key);
        if !same_frame {
            self.req_prefix = pyjson::array_frame(body, key).map(|(prefix, suffix)| {
                let mut h = Sha256::new();
                h.update(prefix.as_bytes());
                let len = prefix.len();
                ReqPrefix { frame_h: frame_h.to_owned(), key: key.to_owned(), suffix, states: vec![(h, len)] }
            });
        }
        let Some(rp) = self.req_prefix.as_mut() else {
            return if cache_points.is_empty() {
                pyjson::hash_object(body, pyjson::DEFAULT)
            } else {
                pyjson::hash_object_with_marked(body, key, items, cache_points, mark_cloned, pyjson::DEFAULT)
            };
        };
        let first_mark = cache_points.iter().copied().min().unwrap_or(items.len()).min(items.len());
        let reuse = keep.min(first_mark).min(rp.states.len().saturating_sub(1));
        rp.states.truncate(reuse + 1);
        let (mut hasher, mut bytes) = rp.states[reuse].clone();
        for (i, item) in items.iter().enumerate().skip(reuse) {
            if i > 0 {
                hasher.update(pyjson::DEFAULT.item_sep.as_bytes());
                bytes += pyjson::DEFAULT.item_sep.len();
            }
            if cache_points.contains(&i) {
                let marked = mark_cloned(item);
                bytes += pyjson::update_hash_value(&mut hasher, &marked, pyjson::DEFAULT);
            } else {
                bytes += pyjson::update_hash_value(&mut hasher, item, pyjson::DEFAULT);
                if i < first_mark {
                    rp.states.push((hasher.clone(), bytes));
                }
            }
        }
        hasher.update(rp.suffix.as_bytes());
        bytes += rp.suffix.len();
        (util::digest_hex(&hasher.finalize()), bytes)
    }

    pub fn response(&mut self, n: i64, ok: bool, mut fields: Map<String, Value>) {
        self.ensure_loaded();
        if let Some(Value::Array(out)) = fields.remove("output") {
            let mut pending = String::new();
            let hs: Vec<Value> = out.iter().map(|it| Value::String(self.put_buffered(it, &mut pending))).collect();
            self.flush_blobs(&pending);
            fields.insert("output".into(), Value::Array(hs));
        }
        let mut rec = Map::new();
        rec.insert("n".into(), json!(n));
        rec.insert("kind".into(), json!("response"));
        rec.insert("ts".into(), ts());
        rec.insert("ok".into(), json!(ok));
        rec.extend(fields);
        self.write(Value::Object(rec));
    }

    /// Something else about request n, e.g. a streamed reasoning summary ("summary", text=...).
    pub fn note(&mut self, n: Option<i64>, kind: &str, fields: Map<String, Value>) {
        self.ensure_loaded();
        let mut rec = Map::new();
        rec.insert("n".into(), n.map(Value::from).unwrap_or(Value::Null));
        rec.insert("kind".into(), json!(kind));
        rec.insert("ts".into(), ts());
        rec.extend(fields);
        self.write(Value::Object(rec));
    }

    /// A context edit: the items before it (without this turn's tail) and after it.
    pub fn edit(&mut self, turn: i64, when: &str, old: &[Value], new: &[Value]) {
        self.ensure_loaded();
        let mut pending = String::new();
        let before: Vec<String> = old.iter().map(|it| self.put_buffered(it, &mut pending)).collect();
        let after: Vec<String> = new.iter().map(|it| self.put_buffered(it, &mut pending)).collect();
        self.flush_blobs(&pending);
        let (ib, ia): (HashSet<&String>, HashSet<&String>) = (before.iter().collect(), after.iter().collect());
        let removed: Vec<&String> = before.iter().filter(|h| !ia.contains(h)).collect();
        let added: Vec<&String> = after.iter().filter(|h| !ib.contains(h)).collect();
        let rec = json!({"kind": "edit", "ts": ts(), "turn": turn, "when": when, "removed": removed,
                         "added": added, "after": after});
        self.write(rec);
    }

    fn write(&self, rec: Value) {
        let _ = util::append_line(&self.requests, &pyjson::to_string(&rec, COMPACT));
    }
}

/// Rebuilds what a run's model calls sent and received, and what its context edits did, from its trace dir.
pub struct Reader {
    pub blobs: HashMap<String, Value>,
    pub requests: BTreeMap<i64, Value>,
    pub responses: BTreeMap<i64, Vec<Value>>,
    pub edits: Vec<Value>,
    pub notes: Vec<Value>,
}

impl Reader {
    pub fn new(dir: &Path) -> Reader {
        Self::from_records(lines(&dir.join("blobs.jsonl")), lines(&dir.join("requests.jsonl")))
    }

    pub(super) fn from_records(values: Vec<Value>, records: Vec<Value>) -> Reader {
        let mut blobs = HashMap::new();
        for mut rec in values {
            if let (Some(h), Some(v)) = (rec.get("h").and_then(Value::as_str).map(str::to_owned), rec.get_mut("v")) {
                blobs.insert(h, v.take());
            }
        }
        let (mut requests, mut responses, mut edits, mut notes) = (BTreeMap::new(), BTreeMap::new(), vec![], vec![]);
        let mut last: Vec<String> = vec![];
        for mut rec in records {
            match rec.get("kind").and_then(Value::as_str) {
                Some("request") => {
                    let keep = rec.get("keep").and_then(Value::as_u64).unwrap_or(0) as usize;
                    last.truncate(keep);
                    last.extend(hashes(rec.get("add")));
                    rec["list"] = json!(last);
                    let n = rec.get("n").and_then(Value::as_i64).unwrap_or(0);
                    requests.insert(n, rec);
                }
                Some("edit") => edits.push(rec),
                Some("response") => {
                    let n = rec.get("n").and_then(Value::as_i64).unwrap_or(0);
                    responses.entry(n).or_insert_with(Vec::new).push(rec);
                }
                _ => notes.push(rec),
            }
        }
        Reader { blobs, requests, responses, edits, notes }
    }

    /// Request n exactly as it was sent.
    pub fn body(&self, n: i64) -> Option<Value> {
        let rec = self.requests.get(&n)?;
        let mut frame = self.blobs.get(rec.get("frame")?.as_str()?)?.as_object()?.clone();
        let mut items = Vec::new();
        for (i, hash) in rec.get("list")?.as_array()?.iter().enumerate() {
            let mut item = self.blobs.get(hash.as_str()?)?.clone();
            if marked(rec, i) {
                mark(&mut item);
            }
            items.push(item);
        }
        frame.insert(rec.get("key")?.as_str()?.to_string(), Value::Array(items));
        Some(Value::Object(frame))
    }

    pub fn check(&self, n: i64) -> bool {
        match (self.body(n), self.requests.get(&n).and_then(|r| r.get("sha")).and_then(Value::as_str)) {
            (Some(b), Some(want)) => sha(&pyjson::dumps(&b)) == want,
            _ => false,
        }
    }

    /// Reuse the digest of the unchanged start of the previous request. This also works for a
    /// retry, an edit in the middle, and Anthropic cache markers that move from call to call.
    pub fn mismatches(&self) -> Vec<i64> {
        let mut verifier = Verifier::default();
        self.requests
            .iter()
            .filter(|(_, record)| verifier.check(&self.blobs, record) != Some(true))
            .map(|(&n, _)| n)
            .collect()
    }

    pub fn output(&self, n: i64) -> Option<Vec<Value>> {
        for rec in self.responses.get(&n)? {
            if rec.get("ok") == Some(&json!(true)) {
                if let Some(out) = rec.get("output").and_then(Value::as_array) {
                    return Some(
                        out.iter().filter_map(|h| h.as_str().and_then(|h| self.blobs.get(h).cloned())).collect(),
                    );
                }
            }
        }
        None
    }
}

#[derive(Default)]
struct Verifier<'a> {
    frame: Option<(&'a str, &'a str)>,
    prefix: Sha256,
    suffix: String,
    // One hash state per item of the preceding request, including its cache marker if present.
    states: Vec<(&'a str, bool, Sha256)>,
}

impl<'a> Verifier<'a> {
    fn check(&mut self, blobs: &HashMap<String, Value>, rec: &'a Value) -> Option<bool> {
        let frame = rec.get("frame")?.as_str()?;
        let key = rec.get("key")?.as_str()?;
        if self.frame != Some((frame, key)) {
            let (prefix, suffix) = pyjson::array_frame(blobs.get(frame)?.as_object()?, key)?;
            self.prefix = Sha256::new_with_prefix(prefix);
            self.suffix = suffix;
            self.frame = Some((frame, key));
            self.states.clear();
        }
        let list = rec.get("list")?.as_array()?;
        self.states.truncate(list.len());
        for (i, hash) in list.iter().enumerate() {
            let id = hash.as_str()?;
            let cached = marked(rec, i);
            if self.states.get(i).is_some_and(|&(h, c, _)| h == id && c == cached) {
                continue;
            }
            self.states.truncate(i);
            let mut digest = self.last();
            if i > 0 {
                digest.update(pyjson::DEFAULT.item_sep);
            }
            let item = blobs.get(id)?;
            if cached {
                let mut copy = item.clone();
                mark(&mut copy);
                digest.update(pyjson::dumps(&copy));
            } else {
                digest.update(pyjson::dumps(item));
            }
            self.states.push((id, cached, digest));
        }
        let mut digest = self.last();
        digest.update(&self.suffix);
        Some(format!("{:x}", digest.finalize()) == rec.get("sha")?.as_str()?)
    }

    fn last(&self) -> Sha256 {
        self.states.last().map_or(&self.prefix, |(_, _, digest)| digest).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_dir_sits_beside_the_session() {
        assert_eq!(trace_dir(Path::new("/h/.freehand/sessions/abc")), PathBuf::from("/h/.freehand/trace/abc"));
        assert_eq!(trace_dir(Path::new("/tmp/run")), PathBuf::from("/tmp/.run.trace"));
    }

    #[test]
    fn request_hashes_survive_float_round_trips_through_the_trace() {
        let dir = tempfile::tempdir().unwrap();
        let mut trace = Trace::new(dir.path());
        let body = json!({"temperature":0.24744098492908506,"input":[{"value":35035227098060.812}]});
        let n = trace.request(body.as_object().unwrap(), "input", 1, &[]);
        let reader = Reader::new(dir.path());
        assert_eq!(reader.body(n).unwrap(), body);
        assert!(reader.check(n));
        assert!(reader.mismatches().is_empty());
    }

    #[test]
    fn a_damaged_blob_header_does_not_panic_on_resume() {
        let d = tempfile::tempdir().unwrap();
        let partial = format!("{{\"h\":\"{}字\n", "a".repeat(63));
        std::fs::write(d.path().join("blobs.jsonl"), partial).unwrap();
        let mut trace = Trace::new(d.path());
        let hash = trace.put(&json!("ok"));
        assert_eq!(Reader::new(d.path()).blobs[&hash], "ok");
    }

    #[test]
    fn a_missing_blob_cannot_turn_a_request_into_a_shorter_valid_body() {
        let dir = tempfile::tempdir().unwrap();
        let mut trace = Trace::new(dir.path());
        let body = json!({"input":[{"text":"first"}, {"text":"last"}]});
        let n = trace.request(body.as_object().unwrap(), "input", 1, &[]);
        let mut reader = Reader::new(dir.path());
        reader.blobs.remove(reader.requests[&n]["list"][0].as_str().unwrap());
        assert!(reader.body(n).is_none());
        assert!(!reader.check(n));
        assert_eq!(reader.mismatches(), [n]);
    }

    #[test]
    fn verification_matches_full_reconstruction_for_retries_edits_and_moving_cache_points() {
        let dir = tempfile::tempdir().unwrap();
        let mut trace = Trace::new(dir.path());
        let mut body = json!({
            "nested":{"messages":"<items>"},
            "messages":[],
            "other":[{"messages":"<items>"}],
            "text":"🌏\t\n\""
        });
        trace.request(body.as_object().unwrap(), "messages", 1, &[]);
        for n in 0..15 {
            if n == 6 {
                body["text"] = json!("new frame after the array");
            }
            if n == 9 {
                body["messages"].as_array_mut().unwrap().truncate(2);
            }
            let item = json!({"content":[{"text":format!("{}💬", n % 3)}]});
            body["messages"].as_array_mut().unwrap().push(item);
            for _ in 0..2 {
                trace.request(body.as_object().unwrap(), "messages", 1, &[n % 2, n % 4]);
            }
        }
        let mut r = Reader::new(dir.path());
        assert!(r.mismatches().is_empty());
        r.requests.get_mut(&5).unwrap()["sha"] = json!("damaged");
        r.requests.get_mut(&6).unwrap()["frame"] = json!("missing");
        r.requests.get_mut(&11).unwrap()["cache_points"] = json!([]);
        let bad: Vec<_> = r.requests.keys().copied().filter(|&n| !r.check(n)).collect();
        assert_eq!(bad, [5, 6, 11]);
        assert_eq!(r.mismatches(), bad);
    }

    #[test]
    fn requests_rebuild_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = Trace::new(dir.path());
        let mut body = Map::new();
        body.insert("model".into(), json!("m"));
        body.insert("input".into(), json!([{"role": "user", "content": [{"type": "text", "text": "hé"}]}]));
        let n1 = t.request(&body, "input", 1, &[]);
        body["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "assistant", "content": [{"type": "text", "text": "x"}]}));
        let n2 = t.request(&body, "input", 2, &[0]);
        t.response(
            n2,
            true,
            serde_json::from_value(json!({"output": [{"a": 1}], "usage": {"input_tokens": 3}})).unwrap(),
        );
        let r = Reader::new(dir.path());
        assert!(r.check(n1) && r.check(n2));
        assert_eq!(r.requests[&n2]["keep"], 1);
        let rebuilt = r.body(n2).unwrap();
        assert_eq!(rebuilt["input"][0]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(r.output(n2).unwrap(), vec![json!({"a": 1})]);
        // a reopened trace continues the numbering and the list
        let mut t2 = Trace::new(dir.path());
        assert_eq!(t2.request(&body, "input", 3, &[]), 3);
        assert_eq!(Reader::new(dir.path()).requests[&3]["keep"], 2);
    }
}
