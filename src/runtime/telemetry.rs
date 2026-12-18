//! FreehandR-only tuning statistics. One aggregate per day, conversation, helper and outcome.
//! Never store a path, the command, its output, a request, a helper reply or a free-form error.
pub(crate) mod proof;
use super::{auth, tuning};
use crate::{pyjson, util};
use chrono::{Datelike, Local};
use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

const FILE: &str = "freehandr-tuning.sqlite3";
const RETENTION: i32 = 30;
const UNAVAILABLE: &str = "Cannot read local tuning statistics. Check freehandr-tuning.sqlite3 in FREEHAND_HOME.";

// Always compare standalone ordinary strings, even if tool text contains a special-token literal.
// This is a fixed reference encoding, not a guess about a provider's billing tokenizer.
fn count(text: &str) -> i64 {
    tiktoken::get_encoding("o200k_base").expect("embedded o200k_base vocabulary").count(text) as i64
}

#[derive(Default, Debug, PartialEq)]
pub(crate) struct Savings {
    pub edits: i64,
    pub before: i64,
    pub after: i64,
    pub chars_before: i64,
    pub chars_after: i64,
}

impl Savings {
    pub fn measure(&mut self, before: &str, after: &str) {
        self.edits += 1;
        self.chars_before += if before.is_ascii() { before.len() } else { before.chars().count() } as i64;
        self.chars_after += if after.is_ascii() { after.len() } else { after.chars().count() } as i64;
        self.before += count(before);
        self.after += count(after);
    }

    pub fn measure_cached(&mut self, before: &str, after: &str, cache: &mut std::collections::HashMap<String, i64>) {
        self.edits += 1;
        self.chars_before += if before.is_ascii() { before.len() } else { before.chars().count() } as i64;
        self.chars_after += if after.is_ascii() { after.len() } else { after.chars().count() } as i64;
        let b = match cache.get(before) {
            Some(&n) => n,
            None => {
                let n = count(before);
                cache.insert(before.to_owned(), n);
                n
            }
        };
        let a = match cache.get(after) {
            Some(&n) => n,
            None => {
                let n = count(after);
                cache.insert(after.to_owned(), n);
                n
            }
        };
        self.before += b;
        self.after += a;
    }

    fn numbers(&self) -> Value {
        json!({"edits":self.edits, "tokens_before":self.before, "tokens_after":self.after,
            "tokens_saved":self.before-self.after,"chars_before":self.chars_before,"chars_after":self.chars_after})
    }
}

pub(crate) enum Outcome {
    Compressed(Savings),
    Skipped(&'static str),
    Unchanged,
    Failed(&'static str),
    Incomplete,
}

// Forks inherit the model's session_id but have independent directories. Don't key by provider affinity.
fn key(dir: &Path) -> String {
    util::sha_hex(dir.file_name().unwrap_or_default().as_encoded_bytes())
}

fn open(path: &Path, write: bool) -> Result<Option<Connection>, ()> {
    if !path.is_absolute() {
        return Err(());
    }
    // Never open and close a second file descriptor on an existing SQLite database. On POSIX that
    // can release locks held by another connection in the same process (e.g. concurrent web chats).
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound && !write => return Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Err(e) = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) {
                if e.kind() != ErrorKind::AlreadyExists {
                    return Err(());
                }
            }
            path.symlink_metadata().map_err(|_| ())?
        }
        Err(_) => return Err(()),
    };
    if !meta.is_file() || meta.nlink() != 1 || meta.permissions().mode() & 0o077 != 0 {
        return Err(());
    }
    let mode = if write { OpenFlags::SQLITE_OPEN_READ_WRITE } else { OpenFlags::SQLITE_OPEN_READ_ONLY };
    // Resolve system aliases such as /tmp on macOS, not the final component.
    let path = path.parent().ok_or(())?.canonicalize().map_err(|_| ())?.join(path.file_name().ok_or(())?);
    let db = Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NOFOLLOW).map_err(|_| ())?;
    db.busy_timeout(Duration::from_millis(50)).map_err(|_| ())?;
    if write {
        // WAL + NORMAL avoids full-fsync stalls on every bash/model telemetry sample while staying crash-safe.
        let _ = db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;");
    }
    Ok(Some(db))
}

pub(crate) struct Sample {
    session: String,
    helper: &'static str,
    pub elapsed: Duration,
    pub anchor: Option<proof::Anchor>,
}

struct CachedWriter {
    path: PathBuf,
    dev: u64,
    ino: u64,
    db: Connection,
    schema_ready: bool,
    last_pruned_day: Option<i32>,
}

static WRITER_CACHE: LazyLock<Mutex<Option<CachedWriter>>> = LazyLock::new(|| Mutex::new(None));

fn with_cached_writer<R>(path: &Path, f: impl FnOnce(&mut CachedWriter) -> R) -> Result<R, ()> {
    if !path.is_absolute() {
        return Err(());
    }
    let mut guard = WRITER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let reuse = guard.as_ref().is_some_and(|c| {
        c.path == path
            && path.symlink_metadata().is_ok_and(|m| {
                m.is_file()
                    && m.nlink() == 1
                    && m.permissions().mode() & 0o077 == 0
                    && m.dev() == c.dev
                    && m.ino() == c.ino
            })
    });
    if !reuse {
        *guard = None;
        let Some(db) = open(path, true)? else {
            return Err(());
        };
        let meta = path.symlink_metadata().map_err(|_| ())?;
        *guard = Some(CachedWriter {
            path: path.to_path_buf(),
            dev: meta.dev(),
            ino: meta.ino(),
            db,
            schema_ready: false,
            last_pruned_day: None,
        });
    }
    Ok(f(guard.as_mut().unwrap()))
}

const DAILY_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS daily (
            day INTEGER, session TEXT, helper TEXT, kind TEXT, reason TEXT,
            calls INTEGER, edits INTEGER, tokens_before INTEGER, tokens_after INTEGER,
            chars_before INTEGER, chars_after INTEGER, timed INTEGER, micros INTEGER, latest INTEGER,
            PRIMARY KEY(day, session, helper, kind, reason)) WITHOUT ROWID;";

impl Sample {
    pub fn new(session: &Path, helper: &'static str) -> Self {
        Self { session: key(session), helper, elapsed: Duration::ZERO, anchor: None }
    }

    // A full disk or a locked database must not break a tool result or change what goes to the model.
    pub fn record(self, outcome: Outcome) {
        let Some(_guard) = tuning::Tuning::recording_guard() else { return };
        let path = auth::home().join(FILE);
        let now = Local::now();
        let _ = with_cached_writer(&path, |w| {
            let day = now.num_days_from_ce();
            let init_schema = !w.schema_ready;
            let prune = w.last_pruned_day != Some(day);
            if self.write_with(&mut w.db, outcome, now, init_schema, prune).is_ok() {
                w.schema_ready = true;
                w.last_pruned_day = Some(day);
            }
        });
    }

    #[cfg(test)]
    fn write(&self, db: &mut Connection, outcome: Outcome, now: chrono::DateTime<Local>) -> rusqlite::Result<()> {
        self.write_with(db, outcome, now, true, true)
    }

    fn write_with(
        &self,
        db: &mut Connection,
        outcome: Outcome,
        now: chrono::DateTime<Local>,
        init_schema: bool,
        prune: bool,
    ) -> rusqlite::Result<()> {
        let day = now.num_days_from_ce();
        let empty = Savings::default();
        let (kind, reason, s) = match &outcome {
            Outcome::Compressed(s) => ("compressed", "o200k_base", s),
            Outcome::Unchanged => ("unchanged", "no_gain", &empty),
            Outcome::Skipped(r) => ("skipped", *r, &empty),
            Outcome::Failed(r) => ("failed", *r, &empty),
            Outcome::Incomplete => ("incomplete", "request_incomplete", &empty),
        };
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if init_schema {
            tx.execute_batch(DAILY_SCHEMA)?;
            tx.execute_batch(proof::SCHEMA)?;
        }
        if prune {
            tx.execute("DELETE FROM proof WHERE day <= ?", [day - RETENTION])?;
            tx.execute("DELETE FROM daily WHERE day <= ?", [day - RETENTION])?;
        }
        if let (Outcome::Compressed(_), Some(anchor)) = (&outcome, &self.anchor) {
            let mut stmt = tx.prepare_cached("INSERT INTO proof(day,session,helper,anchor) VALUES (?,?,?,?)")?;
            stmt.execute(params![day, self.session, self.helper, pyjson::to_string(&anchor.value(), pyjson::COMPACT)])?;
        }
        let mut stmt = tx.prepare_cached(
            "INSERT INTO daily VALUES (?,?,?,?,?,1,?,?,?,?,?,?,?,?)
            ON CONFLICT DO UPDATE SET calls=calls+1, edits=edits+excluded.edits,
                tokens_before=tokens_before+excluded.tokens_before, tokens_after=tokens_after+excluded.tokens_after,
                chars_before=chars_before+excluded.chars_before, chars_after=chars_after+excluded.chars_after,
                timed=timed+excluded.timed, micros=micros+excluded.micros, latest=max(latest,excluded.latest)",
        )?;
        stmt.execute(params![
            day,
            self.session,
            self.helper,
            kind,
            reason,
            s.edits,
            s.before,
            s.after,
            s.chars_before,
            s.chars_after,
            !self.elapsed.is_zero(),
            self.elapsed.as_micros() as i64,
            now.timestamp_micros()
        ])?;
        drop(stmt);
        tx.commit()
    }
}

#[derive(Default)]
struct Stats {
    compressed: i64,
    skipped: i64,
    unchanged: i64,
    failed: i64,
    incomplete: i64,
    savings: Savings,
    estimated: Savings,
    timed: i64,
    micros: i64,
    success: i64,
    failure: i64,
    valid: i64,
    reasons: BTreeMap<String, i64>,
}

impl Stats {
    fn summary(&self, enabled: bool, found: bool, now: i64, method: &str) -> Value {
        let health = if !enabled {
            "off"
        } else if !found {
            "unavailable"
        } else if self.failure > self.valid {
            "degraded"
        } else if self.success > now - 86_400_000_000 {
            "active"
        } else {
            "idle"
        };
        let s = &self.savings;
        let eligible = self.compressed + self.failed + self.unchanged + self.incomplete;
        let avg = (self.timed > 0).then(|| util::round(self.micros as f64 / self.timed as f64 / 1000., 2));
        json!({"health":health, "enabled":enabled, "found":found, "method":method,
            "eligible":eligible, "compressed":self.compressed, "skipped":self.skipped, "failed":self.failed,
            "unchanged":self.unchanged, "incomplete":self.incomplete, "reasons":self.reasons,
            "timeouts":self.reasons.get("timeout").copied().unwrap_or(0), "avg_ms":avg,
            "last_success":(self.success>0).then_some(self.success / 1_000_000),
            "last_failure":(self.failure>0).then_some(self.failure / 1_000_000),
            "legacy_estimate":self.estimated.numbers(), "edits":s.edits,
            "tokens_before":s.before, "tokens_after":s.after,
            "tokens_saved":s.before - s.after, "chars_before":s.chars_before, "chars_after":s.chars_after})
    }
}

fn read(db: &Connection, day: i32, days: i32, session: Option<&Path>) -> rusqlite::Result<[Stats; 2]> {
    let mut stats = [Stats::default(), Stats::default()];
    let mut stmt = db.prepare(
        "SELECT helper,kind,reason,sum(calls),sum(edits),sum(tokens_before),sum(tokens_after),
            sum(chars_before),sum(chars_after),sum(timed),sum(micros),max(latest)
        FROM daily WHERE day > ?1 AND day <= ?2 AND (?3 IS NULL OR session=?3) GROUP BY helper,kind,reason",
    )?;
    let mut rows = stmt.query(params![day - days, day, session.map(key)])?;
    while let Some(row) = rows.next()? {
        let helper: String = row.get(0)?;
        let t = match helper.as_str() {
            "rtk" => &mut stats[0],
            "pxpipe" => &mut stats[1],
            _ => continue,
        };
        let kind: String = row.get(1)?;
        let calls: i64 = row.get(3)?;
        let latest: i64 = row.get(11)?;
        match kind.as_str() {
            "compressed" => {
                t.compressed += calls;
                t.success = t.success.max(latest);
                t.valid = t.valid.max(latest);
            }
            "skipped" => t.skipped += calls,
            "unchanged" => {
                t.unchanged += calls;
                t.valid = t.valid.max(latest);
            }
            "failed" => {
                t.failed += calls;
                t.failure = t.failure.max(latest);
            }
            "incomplete" => t.incomplete += calls,
            _ => continue,
        }
        if kind != "compressed" {
            t.reasons.insert(row.get(2)?, calls);
        }
        // Pre-tokenizer RTK rows have an empty reason. Never fold estimates into measured totals.
        let totals = if helper == "rtk" && kind == "compressed" && row.get::<_, String>(2)?.is_empty() {
            &mut t.estimated
        } else {
            &mut t.savings
        };
        totals.edits += row.get::<_, i64>(4)?;
        totals.before += row.get::<_, i64>(5)?;
        totals.after += row.get::<_, i64>(6)?;
        totals.chars_before += row.get::<_, i64>(7)?;
        totals.chars_after += row.get::<_, i64>(8)?;
        t.timed += row.get::<_, i64>(9)?;
        t.micros += row.get::<_, i64>(10)?;
    }
    Ok(stats)
}

pub(crate) fn report(days: i32, session: Option<&Path>) -> Result<Value, &'static str> {
    if !(1..=RETENTION).contains(&days) {
        return Err("Choose 1 to 30 days.");
    }
    let prefs = tuning::Tuning::load().map_err(|_| "Check freehandr-tuning.json in FREEHAND_HOME.")?;
    let now = Local::now();
    let [rtk, px] = match open(&auth::home().join(FILE), false).map_err(|_| UNAVAILABLE)? {
        Some(db) => read(&db, now.num_days_from_ce(), days, session).map_err(|_| UNAVAILABLE)?,
        None => Default::default(),
    };
    let stamp = now.timestamp_micros();
    Ok(json!({"days":days,"session_only":session.is_some(),"telemetry":prefs.telemetry,
        "rtk":rtk.summary(prefs.rtk, tuning::rtk_bin().is_some(), stamp, "o200k_base_bodies"),
        "pxpipe":px.summary(prefs.pxpipe, tuning::pxpipe_socket().is_some(), stamp, "o200k_base_receipts")}))
}

pub(crate) fn clear() -> Result<(), &'static str> {
    let path = auth::home().join(FILE);
    *WRITER_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    if path.try_exists().map_err(|_| UNAVAILABLE)? {
        let mut db = open(&path, true).map_err(|_| UNAVAILABLE)?.ok_or(UNAVAILABLE)?;
        db.execute_batch("PRAGMA secure_delete=ON;").map_err(|_| UNAVAILABLE)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|_| UNAVAILABLE)?;
        tx.execute_batch(DAILY_SCHEMA).map_err(|_| UNAVAILABLE)?;
        tx.execute_batch(proof::SCHEMA).map_err(|_| UNAVAILABLE)?;
        tx.execute_batch("DELETE FROM proof; DELETE FROM daily;").map_err(|_| UNAVAILABLE)?;
        tx.commit().map_err(|_| UNAVAILABLE)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Outcome::*, *};
    use chrono::Days;

    #[test]
    fn aggregate_by_calendar_day_session_and_helper_then_expire() {
        let mut db = Connection::open_in_memory().unwrap();
        let now = Local::now();
        let day = now.num_days_from_ce();
        let dir = Path::new("private-original");
        let mut rtk = Sample::new(dir, "rtk");
        let px = Sample::new(Path::new("private-fork"), "pxpipe");
        for ago in [30, 29, 7, 6, 0, 0] {
            rtk.write(&mut db, Skipped("size"), now.checked_sub_days(Days::new(ago)).unwrap()).unwrap();
        }
        rtk.elapsed = Duration::from_micros(2500);
        let saved = Savings { edits: 1, before: 101, after: 10, chars_before: 401, chars_after: 40 };
        rtk.write(&mut db, Compressed(saved), now).unwrap();
        rtk.elapsed = Duration::from_micros(3500);
        let later = now + chrono::Duration::seconds(1);
        rtk.write(&mut db, Failed("timeout"), later).unwrap();
        px.write(&mut db, Incomplete, now).unwrap();
        px.write(&mut db, Unchanged, now).unwrap();
        assert_eq!(read(&db, day, 1, None).unwrap()[0].skipped, 2);
        assert_eq!(read(&db, day, 7, None).unwrap()[0].skipped, 3);
        assert_eq!(read(&db, day, 31, None).unwrap()[0].skipped, 5); // oldest row removed, not just hidden
        let [r, p] = read(&db, day, 30, Some(dir)).unwrap();
        assert_eq!(p.incomplete, 0);
        let report = r.summary(true, true, later.timestamp_micros(), "estimate");
        assert_eq!(report["eligible"], 2);
        assert_eq!(report["health"], "degraded");
        assert_eq!(report["avg_ms"], 3.0);
        assert_eq!(report["tokens_saved"], 91);
        assert_eq!(report["timeouts"], 1);
        assert_eq!(report["last_success"], now.timestamp());
        assert_eq!(report["last_failure"], later.timestamp());
        assert_eq!(r.summary(false, true, 0, "")["health"], "off");
        assert_eq!(r.summary(true, false, 0, "")["health"], "unavailable");
        let [_, p] = read(&db, day, 1, None).unwrap();
        assert_eq!((p.incomplete, p.unchanged, p.savings.edits), (1, 1, 0));
        rtk.write(&mut db, Unchanged, later + chrono::Duration::seconds(1)).unwrap();
        let [r, _] = read(&db, day, 1, None).unwrap();
        assert_eq!(r.summary(true, true, later.timestamp_micros(), "")["health"], "active");
        assert_eq!(r.summary(true, true, later.timestamp_micros() + 86_400_000_000, "")["health"], "idle");
    }

    #[test]
    fn never_follow_a_database_link_or_write_a_public_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(FILE);
        assert!(open(&path, false).unwrap().is_none());
        let target = tmp.path().join("unrelated");
        std::fs::write(&target, b"unchanged").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(open(&path, true).is_err() && open(&path, false).is_err());
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(open(&target, true).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"unchanged");
    }
}
