//! Link counts to existing local evidence. No output, file paths or model text in the index or export.
use super::*;
use crate::runtime::{
    agent::truncate_middle,
    calltrace::{self, Reader},
};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS proof (
    day INTEGER, session TEXT, helper TEXT, anchor TEXT);
    CREATE INDEX IF NOT EXISTS proof_day ON proof(day);
    CREATE INDEX IF NOT EXISTS proof_session ON proof(session, day);";

pub(crate) enum Anchor {
    Result { turn: u64, call: u64, limit: usize, raw: String, shown: String },
    // One numeric batch per acknowledged request: input index, exit code and duration in tenths.
    Receipts(i64, Vec<(usize, i32, u32)>),
}

impl Anchor {
    pub fn result(log: &Path, limit: usize, raw: &str, shown: &str) -> Option<Self> {
        let (turn, call) = log.file_stem()?.to_str()?.strip_prefix('t')?.split_once("_c")?;
        Some(Self::Result {
            turn: turn.parse().ok()?,
            call: call.parse().ok()?,
            limit,
            raw: util::sha_hex(raw.as_bytes()),
            shown: util::sha_hex(shown.as_bytes()),
        })
    }

    pub(super) fn value(&self) -> Value {
        match self {
            Self::Result { turn, call, limit, raw, shown } => json!([turn, call, limit, raw, shown]),
            Self::Receipts(request, pairs) => json!([request, pairs]),
        }
    }
}

const MISSING: &str = "The original log or request trace is missing, incomplete or inaccessible.";
const CHANGED: &str = "A log, trace or proof reference no longer matches. Nothing was verified.";
const LARGE: &str = "This chat exceeds the local verification limit. No partial total was verified.";
type ResultOf<T> = Result<T, &'static str>;

type Snapshot = ([Stats; 2], Vec<(String, Value)>);

/// A single database snapshot, released before reading files or tokenizing. Older profiles have no index.
fn snapshot(dir: &Path, days: i32) -> ResultOf<Snapshot> {
    let Some(mut db) = open(&auth::home().join(FILE), false).map_err(|_| UNAVAILABLE)? else {
        return Ok(Default::default());
    };
    let day = Local::now().num_days_from_ce();
    let tx = db.transaction().map_err(|_| UNAVAILABLE)?;
    let totals = read(&tx, day, days, Some(dir)).map_err(|_| UNAVAILABLE)?;
    let mut anchors = vec![];
    if tx.table_exists(None, "proof").map_err(|_| UNAVAILABLE)? {
        let mut stmt = tx
            .prepare("SELECT helper,anchor FROM proof WHERE session=? AND day>? AND day<=? ORDER BY rowid")
            .map_err(|_| UNAVAILABLE)?;
        let mut rows = stmt.query(params![key(dir), day - days, day]).map_err(|_| UNAVAILABLE)?;
        let mut bytes = 0;
        while let Some(row) = rows.next().map_err(|_| UNAVAILABLE)? {
            let data: String = row.get(1).map_err(|_| CHANGED)?;
            bytes += data.len();
            if bytes > 8_000_000 || anchors.len() >= 10_000 {
                return Err(LARGE);
            }
            anchors.push((row.get(0).map_err(|_| CHANGED)?, serde_json::from_str(&data).map_err(|_| CHANGED)?));
        }
    }
    Ok((totals, anchors))
}

// Never open a path taken from the transcript, a tool result or a database row. Allow only fixed
// subdirectories and numeric log names. Keep previews out of both the report and the database.
fn read_local(dir: &Path, file: &str, max: u64) -> ResultOf<String> {
    if dir.is_symlink() || dir.parent().is_none_or(Path::is_symlink) {
        return Err(MISSING);
    }
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(file))
        .map_err(|_| MISSING)?;
    let meta = f.metadata().map_err(|_| MISSING)?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(MISSING);
    }
    if meta.len() > max {
        return Err(LARGE);
    }
    let mut data = String::with_capacity(meta.len() as usize);
    f.take(max + 1).read_to_string(&mut data).map_err(|_| CHANGED)?;
    if data.len() as u64 > max {
        return Err(LARGE);
    }
    Ok(data)
}

fn trace(dir: &Path) -> ResultOf<Reader> {
    let root = calltrace::trace_dir(dir);
    let lines = |file, max| -> ResultOf<Vec<Value>> {
        read_local(&root, file, max)?.lines().map(|s| serde_json::from_str(s).map_err(|_| CHANGED)).collect()
    };
    let requests = lines("requests.jsonl", 16_000_000)?;
    // Reader reconstructs every prefix. Bound expanded history, not just the compact file size.
    let (mut last, mut total, mut n) = (0, 0, 0);
    for r in requests.iter().filter(|r| r["kind"] == "request") {
        n += 1;
        let keep = r["keep"].as_u64().ok_or(CHANGED)?;
        if keep > last || r["n"] != n {
            return Err(CHANGED);
        }
        last = keep + r["add"].as_array().ok_or(CHANGED)?.len() as u64;
        total += last;
        if total > 2_000_000 {
            return Err(LARGE);
        }
    }
    let reader = Reader::from_records(lines("blobs.jsonl", 64_000_000)?, requests);
    if reader.requests.is_empty() {
        return Err(MISSING);
    }
    if !reader.mismatches().is_empty() {
        return Err(CHANGED);
    }
    Ok(reader)
}

// Index each distinct body once, even when it reappears on retries or in later conversation history.
fn summaries<'a>(reader: &'a Reader) -> HashMap<String, (i64, &'a str)> {
    let mut results = HashMap::new();
    let mut seen = HashSet::new();
    for (&n, r) in &reader.requests {
        let mut insert = |s: &'a Value| {
            if let Some((text, _)) = s.as_str().and_then(|s| s.rsplit_once('\n')) {
                if text.contains("\n[RTK · full output: ") {
                    results.entry(util::sha_hex(text.as_bytes())).or_insert((n, text));
                }
            }
        };
        for id in r["add"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if !seen.insert(id) {
                continue;
            }
            let Some(item) = reader.blobs.get(id) else { continue };
            if item["type"] == "function_call_output" {
                insert(&item["output"]);
            }
            if item["role"] == "tool" {
                insert(&item["content"]);
            }
            for block in item["content"].as_array().into_iter().flatten() {
                if block["type"] == "tool_result" {
                    insert(&block["content"]);
                }
            }
        }
    }
    results
}

pub(crate) struct Audit {
    pub report: Value,
    pub previews: Vec<Value>,
}

impl Audit {
    pub fn verified(&self) -> bool {
        self.report["status"] == "verified"
    }

    pub fn export(&self, path: &Path) -> ResultOf<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|_| "Choose a new report file. Existing files are not overwritten.")?;
        writeln!(file, "{}", pyjson::to_string(&self.report, pyjson::FILE)).map_err(|_| "Could not write the report.")
    }
}

#[derive(Default)]
struct Recount {
    totals: Savings,
    batches: i64,
}

impl Recount {
    fn result(&self, stored: &Stats) -> Value {
        let matched = self.totals == stored.savings && stored.compressed == self.batches + stored.estimated.edits;
        json!({"matches":matched,"recorded":stored.savings.numbers(),"recounted":self.totals.numbers(),
            "legacy_estimate":stored.estimated.numbers(),"batches":self.batches})
    }

    fn add(&mut self, row: &Savings) {
        self.batches += 1;
        self.totals.edits += row.edits;
        self.totals.before += row.before;
        self.totals.after += row.after;
        self.totals.chars_before += row.chars_before;
        self.totals.chars_after += row.chars_after;
    }
}

fn preview(before: &str, after: &str) -> Value {
    let excerpt = |s: &str| truncate_middle(s, 1200, None);
    json!({"before":excerpt(before),"after":excerpt(after)})
}

fn body(dir: &Path, index: &HashMap<String, (i64, &str)>, a: &Value) -> ResultOf<(i64, Savings, Value)> {
    let turn = a[0].as_u64().ok_or(CHANGED)?;
    let call = a[1].as_u64().ok_or(CHANGED)?;
    let limit = a[2].as_u64().ok_or(CHANGED)? as usize;
    let (n, shown) = *index.get(a[4].as_str().ok_or(CHANGED)?).ok_or(MISSING)?;
    let root = dir.join("log/outputs");
    let name = format!("t{turn:03}_c{call}.txt");
    let log = read_local(&root, &name, 4_000_000)?;
    let raw = log.strip_prefix("$ ").and_then(|s| s.split_once('\n')).ok_or(CHANGED)?.1;
    if a[3] != util::sha_hex(raw.as_bytes()) {
        return Err(CHANGED);
    }
    // Use the original spelling only in the fallback notice (e.g. /tmp vs /private/tmp).
    let label = shown.rsplit_once("\n[RTK · full output: ").and_then(|(_, s)| s.strip_suffix(']')).ok_or(CHANGED)?;
    let baseline = truncate_middle(raw, limit, Some(label));
    let before = if baseline.trim().is_empty() { "" } else { baseline.trim_end_matches('\n') };
    let mut row = Savings::default();
    row.measure(before, shown);
    Ok((n, row, preview(before, shown)))
}

fn receipts(reader: &Reader, a: &Value, token_cache: &mut HashMap<String, i64>) -> ResultOf<(i64, Savings, Value)> {
    let n = a[0].as_i64().ok_or(CHANGED)?;
    let request = reader.requests.get(&n).ok_or(MISSING)?;
    let list = request["list"].as_array().ok_or(CHANGED)?;
    if !reader.responses.get(&n).is_some_and(|v| v.iter().any(|r| r["ok"] == true && r["status"] == "completed")) {
        return Err(MISSING);
    }
    let mut row = Savings::default();
    let mut sample = Value::Null;
    let mut seen = HashSet::new();
    let pairs = a[1].as_array().filter(|a| !a.is_empty() && a.len() <= 2048).ok_or(CHANGED)?;
    for pair in pairs {
        let i = pair[0].as_u64().ok_or(CHANGED)? as usize;
        if !seen.insert(i) {
            return Err(CHANGED);
        }
        let code = pair[1].as_i64().filter(|v| (-255..=255).contains(v)).ok_or(CHANGED)?;
        let t = pair[2].as_u64().filter(|v| *v <= 99_999_999).ok_or(CHANGED)?;
        let id = list.get(i).and_then(Value::as_str).ok_or(CHANGED)?;
        let item = reader.blobs.get(id).filter(|v| v["type"] == "function_call_output").ok_or(CHANGED)?;
        let after = item["output"].as_str().and_then(|s| s.rsplit('\n').next()).ok_or(CHANGED)?;
        let seconds = format!("{}.{}s", t / 10, t % 10);
        let before = format!("[exit {code}, {seconds}]");
        let time = if (1..100).contains(&t) { format!("{}ms", t * 100) } else { seconds };
        if after != format!("[{time} exit {code}]") {
            return Err(CHANGED);
        }
        // Independent of the fast v5 digit-count rule used in the request path.
        row.measure_cached(&before, after, token_cache);
        if sample.is_null() {
            sample = preview(&before, after);
        }
    }
    Ok((n, row, sample))
}

/// A report never contains text from the logs. UI previews are separate, explicit and bounded.
pub(crate) fn verify(dir: &Path, days: i32, show: bool) -> ResultOf<Audit> {
    if !(1..=RETENTION).contains(&days) || dir.is_symlink() || dir.parent().is_none_or(Path::is_symlink) {
        return Err(MISSING);
    }
    let ([rtk, px], anchors) = snapshot(dir, days)?;
    let mut report = json!({"schema":"freehandr-proof-v1","days":days,"encoding":"o200k_base",
        "scope":"standalone tool bodies and confirmed receipts; not billed usage"});
    let mut previews = vec![];
    let (mut bodies, mut tags) = (Recount::default(), Recount::default());
    let mut rows = vec![];
    if !anchors.is_empty() {
        let reader = trace(dir)?;
        report["requests_checked"] = json!(reader.requests.len());
        let index = summaries(&reader);
        let mut seen = HashSet::new();
        let mut token_cache = HashMap::new();
        for (helper, a) in anchors {
            let (n, row, sample) = match helper.as_str() {
                "rtk" => body(dir, &index, &a)?,
                "pxpipe" => receipts(&reader, &a, &mut token_cache)?,
                _ => return Err(CHANGED),
            };
            let locator = if helper == "rtk" { a[4].as_str().ok_or(CHANGED)?.to_owned() } else { n.to_string() };
            if !seen.insert(locator) {
                return Err(CHANGED);
            }
            if helper == "rtk" {
                bodies.add(&row)
            } else {
                tags.add(&row)
            }
            let usage = reader
                .responses
                .get(&n)
                .and_then(|v| v.iter().find(|r| r["ok"] == true))
                .and_then(|r| r["usage"]["input_tokens"].as_u64());
            let mut result = row.numbers();
            result["helper"] = json!(helper);
            result["request"] = json!(n);
            result["provider_input_tokens"] = json!(usage);
            rows.push(result);
            if show && previews.len() < 20 {
                previews.push(sample);
            }
        }
    }
    report["rtk"] = bodies.result(&rtk);
    report["pxpipe"] = tags.result(&px);
    let status = if rows.is_empty() && rtk.compressed == 0 && px.compressed == 0 {
        "empty"
    } else if rows.is_empty() {
        "unavailable"
    } else if report["rtk"]["matches"] != true || report["pxpipe"]["matches"] != true {
        "mismatch"
    } else if rtk.estimated.edits > 0 {
        "partial"
    } else {
        "verified"
    };
    report["status"] = json!(status);
    report["rows"] = Value::Array(rows);
    Ok(Audit { report, previews })
}
