//! A conversation in pages. Only the places where turns start are kept, never the (much larger) command outputs.
//!
//! Journal writes append, even a rewind. Image files from withdrawn messages still occupy their original numbers.
//! A page ends where the next one's first message starts, so a queued message and its work always travel together.
use super::events::page as shown;
use crate::{
    export, session,
    util::{self, s, truthy},
};
use serde_json::{json, Value};
use std::fs::{File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

const LINES: usize = 420;
const BYTES: u64 = 512 * 1024;
const TURNS: usize = 32;

#[derive(Clone, Default)]
struct Start {
    offset: u64,
    line: usize,
    images: usize,
    preview: String,
    at: Value,
}

#[derive(Default)]
pub(crate) struct Index {
    stamp: Option<(u64, u64, i64, i64)>,
    turns: Vec<Start>,
    lines: usize,
    images: usize,
}

impl Index {
    fn extend(&mut self, file: &mut File, meta: &Metadata) -> io::Result<()> {
        let stamp = (meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec());
        let mut offset = 0;
        match self.stamp {
            Some(old) if old == stamp => return Ok(()),
            Some(old) if old.0 == stamp.0 && old.1 < stamp.1 => offset = old.1,
            _ => *self = Self::default(),
        }
        self.stamp = None;
        file.seek(SeekFrom::Start(offset))?;
        let mut reader = BufReader::with_capacity(64 * 1024, file.take(stamp.1 - offset));
        let (mut line, mut complete) = (vec![], true);
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)? as u64;
            if n == 0 {
                break;
            }
            // A writer can still be finishing a record. Never keep that boundary.
            complete &= line.ends_with(b"\n");
            if let Ok(ev) = serde_json::from_slice::<Value>(&line) {
                self.add(&ev, offset);
            }
            offset += n;
        }
        if complete {
            self.stamp = Some(stamp);
        }
        Ok(())
    }

    fn add(&mut self, ev: &Value, offset: u64) {
        match s(ev, "kind") {
            "user" => {
                if !truthy(ev.get("queued")) && !truthy(ev.get("context_only")) {
                    self.turns.push(Start {
                        offset,
                        line: self.lines,
                        images: self.images,
                        preview: util::clip(&session::user_text(s(ev, "text")), 240),
                        at: ev["ts"].clone(),
                    });
                }
                self.images += ev["images"].as_u64().unwrap_or(0) as usize;
            }
            "rewind" => self.turns.truncate(ev["users"].as_u64().unwrap_or(0) as usize),
            _ => {}
        }
        self.lines += 1;
    }

    /// The newest page, or the one that ends at the cursor `before`. None when the conversation went back past it.
    /// `sent` gives only the person's messages, whole, for going through them in the input.
    pub fn page(&mut self, dir: &Path, before: Option<&str>, sent: bool) -> io::Result<Option<Value>> {
        let mut file = match File::open(dir.join("log/journal.jsonl")) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(before.is_none().then(|| json!({"history":[],"previews":[],"older":null})));
            }
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        self.extend(&mut file, &meta)?;
        let (mut end, mut stop) =
            (self.turns.len(), Start { offset: meta.len(), line: self.lines, ..Default::default() });
        if let Some(cursor) = before {
            let at = cursor.split_once(':').and_then(|(n, at)| Some((n.parse().ok()?, at.parse().ok()?)));
            let Some((n, offset)) = at.filter(|(n, _): &(usize, u64)| *n > 0 && *n < end) else { return Ok(None) };
            if self.turns[n].offset != offset {
                return Ok(None); // the turn was withdrawn, not merely followed by more turns
            }
            (end, stop) = (n, self.turns[n].clone());
        }
        let mut first = end.saturating_sub(1);
        while first > end.saturating_sub(TURNS) {
            let prev = &self.turns[first - 1];
            if stop.line - prev.line > LINES || stop.offset - prev.offset > BYTES {
                break;
            }
            first -= 1;
        }
        let start = if first > 0 { self.turns[first].clone() } else { Start::default() };
        let older = if first > 0 { json!(format!("{first}:{}", start.offset)) } else { Value::Null };
        file.seek(SeekFrom::Start(start.offset))?;
        let mut raw = vec![];
        file.take(stop.offset - start.offset).read_to_end(&mut raw)?;
        let mut events: Vec<Value> =
            raw.split(|b| *b == b'\n').filter_map(|line| serde_json::from_slice(line).ok()).collect();
        if sent {
            // Including queued ones, but not the work between them.
            events.retain(|ev| matches!(s(ev, "kind"), "user" | "rewind"));
            let (events, _) = export::active_page(dir, events, first, start.images);
            let own = events.iter().filter(|ev| ev["kind"] == "user" && !truthy(ev.get("context_only")));
            let texts: Vec<_> = own.map(|ev| session::user_text(s(ev, "text"))).collect();
            return Ok(Some(json!({"sent":texts,"older":older})));
        }
        let previews: Vec<_> = match before {
            None => self.turns[..first].iter().map(|t| json!({"text":t.preview,"at":t.at})).collect(),
            Some(_) => vec![],
        };
        let history = shown(dir, events, first, start.images);
        Ok(Some(json!({"history":history,"previews":previews,"older":older})))
    }
}

/// Whether the journal has the reply of the model call that began at `start`. The page shows a reply from the live
/// text until then, and from the journal after.
pub(crate) fn reply_written(dir: &Path, start: u64, size: u64) -> io::Result<bool> {
    if size <= start {
        return Ok(false);
    }
    let mut file = File::open(dir.join("log/journal.jsonl"))?;
    file.seek(SeekFrom::Start(start))?;
    let mut raw = vec![];
    file.take(size - start).read_to_end(&mut raw)?;
    let said = |line: &[u8]| serde_json::from_slice::<Value>(line).is_ok_and(|v| v["kind"] == "assistant");
    Ok(raw.split(|b| *b == b'\n').any(said))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write(dir: &Path, events: &[Value]) {
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let mut f = File::options().create(true).append(true).open(dir.join("log/journal.jsonl")).unwrap();
        for ev in events {
            writeln!(f, "{ev}").unwrap();
        }
    }

    fn turn(n: usize) -> [Value; 2] {
        [
            json!({"ts":n,"turn":n,"kind":"user","text":format!("question {n}"),"images":1}),
            json!({"ts":n,"turn":n,"kind":"assistant","text":format!("answer {n}")}),
        ]
    }

    #[test]
    fn pages_join_up_and_a_rewound_cursor_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::create_dir_all(dir.join("images")).unwrap();
        std::fs::write(dir.join("images/0003.png"), "x").unwrap();
        for n in 0..70 {
            write(dir, &turn(n));
        }
        let mut index = Index::default();
        let page = index.page(dir, None, false).unwrap().unwrap();
        assert_eq!(page["history"][0]["n"], 38);
        assert_eq!(
            (page["previews"].as_array().unwrap().len(), &page["previews"][2]["text"]),
            (38, &json!("question 2"))
        );
        let cursor = page["older"].as_str().unwrap().to_string();
        let older = index.page(dir, Some(&cursor), false).unwrap().unwrap();
        assert_eq!((&older["history"][0]["n"], older["history"].as_array().unwrap().len()), (&json!(6), 64));
        let oldest = index.page(dir, older["older"].as_str(), false).unwrap().unwrap();
        assert!(oldest["older"].is_null());
        // Attachments go by number, so a missing file does not shift the others.
        assert_eq!(oldest["history"][4]["pictures"], json!(["0003.png"]));
        assert_eq!(oldest["history"][0]["pictures"], json!([]));
        let sent = index.page(dir, Some(&cursor), true).unwrap().unwrap();
        assert_eq!((sent["sent"].as_array().unwrap().len(), &sent["sent"][31]), (32, &json!("question 37")));
        write(dir, &[json!({"kind":"rewind","users":38})]);
        write(dir, &turn(99));
        assert!(index.page(dir, Some(&cursor), false).unwrap().is_none());
        let page = index.page(dir, None, false).unwrap().unwrap();
        let last = page["history"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(last["text"], "answer 99");
        assert_eq!(page["history"][page["history"].as_array().unwrap().len() - 2]["n"], 38);
    }
}
