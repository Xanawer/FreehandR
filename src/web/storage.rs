//! The browser's drafts and layout survive a port change. Per-client revisions are part of the same SQLite
//! transaction as the draft update, so a late write from one tab cannot erase a newer edit.
use super::{Error, Result};
use crate::{pyjson, runtime::auth};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const KEYS: &[&str] = &["folded", "next", "theme", "sidebar", "drawer", "codeWrap", "wide", "noside"];

struct CachedDb {
    path: PathBuf,
    ino: u64,
    db: Connection,
    data_version: i64,
    total_bytes: i64,
}
static DB: OnceLock<Mutex<Option<CachedDb>>> = OnceLock::new();

fn db_error(_: rusqlite::Error) -> Error {
    Error::new(500, "Could not access Freehand's saved UI state.")
}

fn query_data_version(db: &Connection) -> Result<i64> {
    db.query_row("PRAGMA data_version", [], |r| r.get(0)).map_err(db_error)
}

fn query_total_bytes(db: &Connection) -> Result<i64> {
    db.query_row("SELECT COALESCE(SUM(length(CAST(value AS BLOB))),0) FROM ui", [], |r| r.get(0)).map_err(db_error)
}

fn open_db() -> Result<CachedDb> {
    let root = auth::home();
    fs::DirBuilder::new().mode(0o700).recursive(true).create(&root)?;
    let path = root.join("workbench.sqlite3");
    let file = fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    let ino = file.metadata()?.ino();
    let db = Connection::open(&path).map_err(db_error)?;
    db.busy_timeout(Duration::from_secs(10)).map_err(db_error)?;
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
        PRAGMA synchronous=NORMAL;
        PRAGMA temp_store=MEMORY;
        CREATE TABLE IF NOT EXISTS ui (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS revisions (key TEXT, client TEXT, seq INTEGER, PRIMARY KEY (key, client));",
    )
    .map_err(db_error)?;
    let data_version = query_data_version(&db)?;
    let total_bytes = query_total_bytes(&db)?;
    Ok(CachedDb { path, ino, db, data_version, total_bytes })
}

fn with_cached<T>(f: impl FnOnce(&mut CachedDb) -> Result<T>) -> Result<T> {
    let lock = DB.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let path = auth::home().join("workbench.sqlite3");
    let same =
        guard.as_ref().is_some_and(|c| c.path == path && fs::symlink_metadata(&path).is_ok_and(|m| m.ino() == c.ino));
    if !same {
        *guard = Some(open_db()?);
    }
    f(guard.as_mut().unwrap())
}

fn with_db<T>(f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
    with_cached(|c| f(&mut c.db))
}

pub(super) fn read() -> Result<Value> {
    with_db(|db| {
        let mut statement = db.prepare_cached("SELECT key,value FROM ui").map_err(db_error)?;
        let rows =
            statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(db_error)?;
        let mut out = json!({});
        for entry in rows {
            let (key, value) = entry.map_err(db_error)?;
            out[key] = Value::String(value);
        }
        Ok(out)
    })
}

fn newer(db: &Transaction<'_>, key: &str, client: &str, seq: i64) -> Result<bool> {
    if client.is_empty() {
        return Ok(true);
    }
    let mut stmt = db
        .prepare_cached(
            "INSERT INTO revisions(key,client,seq) VALUES(?,?,?) ON CONFLICT(key,client)
        DO UPDATE SET seq=excluded.seq WHERE revisions.seq<excluded.seq",
        )
        .map_err(db_error)?;
    let n = stmt.execute(params![key, client, seq]).map_err(db_error)?;
    Ok(n > 0)
}

pub(super) fn patch(data: &Value) -> Result<Value> {
    let changes =
        data["changes"].as_object().filter(|m| m.len() <= 100).ok_or_else(|| Error::bad("Invalid UI state patch."))?;
    let invalid = || Error::bad("Invalid draft revision.");
    let client = match data.get("client") {
        None => "",
        Some(v) => v.as_str().ok_or_else(invalid)?,
    };
    let seq = match data.get("seq") {
        None => 0,
        Some(v) => v.as_i64().ok_or_else(invalid)?,
    };
    if client.chars().count() > 80 || seq < 0 {
        return Err(invalid());
    }
    with_cached(|cached| {
        let tx = cached.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_error)?;
        let dv = query_data_version(&tx)?;
        let mut total_bytes = if dv == cached.data_version { cached.total_bytes } else { query_total_bytes(&tx)? };
        for (key, value) in changes {
            if key.chars().count() > 200 || !(key.starts_with("freehand.") || KEYS.contains(&key.as_str())) {
                return Err(Error::bad("Unknown UI state key."));
            }
            let invalid = || Error::bad("UI state is too large or invalid.");
            let (old_len, saved) = if let Some(map) = value.as_object() {
                let current: Option<String> = tx
                    .prepare_cached("SELECT value FROM ui WHERE key=?")
                    .map_err(db_error)?
                    .query_row([key], |r| r.get(0))
                    .optional()
                    .map_err(db_error)?;
                let old_len = current.as_ref().map_or(0i64, |s| s.len() as i64);
                let mut merged = current
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                for (name, item) in map {
                    if !newer(&tx, &format!("{key}\x1f{name}"), client, seq)? {
                        continue;
                    }
                    // The page drops the oldest text drafts, in the order of the keys, also after it is loaded again.
                    if item.is_null() || key == "freehand.drafts" {
                        merged.as_object_mut().unwrap().shift_remove(name);
                    }
                    if !item.is_null() {
                        merged[name] = item.clone();
                    }
                }
                (old_len, Some(pyjson::to_string(&merged, pyjson::UNICODE)))
            } else if !newer(&tx, key, client, seq)? {
                continue;
            } else {
                let old_len: i64 = tx
                    .query_row("SELECT length(CAST(value AS BLOB)) FROM ui WHERE key=?", [key], |r| r.get(0))
                    .optional()
                    .map_err(db_error)?
                    .unwrap_or(0);
                if value.is_null() {
                    tx.execute("DELETE FROM ui WHERE key=?", [key]).map_err(db_error)?;
                    total_bytes -= old_len;
                    continue;
                }
                (old_len, Some(value.as_str().ok_or_else(invalid)?.to_owned()))
            };
            let saved = saved.unwrap();
            if saved.len() > 48_000_000 {
                return Err(invalid());
            }
            total_bytes += saved.len() as i64 - old_len;
            tx.prepare_cached("INSERT OR REPLACE INTO ui VALUES(?,?)")
                .map_err(db_error)?
                .execute(params![key, saved])
                .map_err(db_error)?;
        }
        if total_bytes > 96_000_000 {
            return Err(Error::bad("Saved drafts exceed 96 MB. Remove some attachments before saving more."));
        }
        tx.commit().map_err(db_error)?;
        cached.data_version = query_data_version(&cached.db)?;
        cached.total_bytes = total_bytes;
        Ok(json!({"ok":true}))
    })
}

/// Activity shares the browser's review times. Reading just this key avoids loading all the saved drafts.
fn seen(db: &Connection) -> Result<serde_json::Map<String, Value>> {
    let text: Option<String> = db
        .query_row("SELECT value FROM ui WHERE key='freehand.seen'", [], |r| r.get(0))
        .optional()
        .map_err(db_error)?;
    Ok(text.and_then(|value| serde_json::from_str(&value).ok()).unwrap_or_default())
}

pub(super) fn read_seen() -> Result<serde_json::Map<String, Value>> {
    with_db(|db| seen(db))
}

#[cfg(feature = "gui")]
pub(crate) fn update_seen(
    update: impl FnOnce(&mut serde_json::Map<String, Value>),
) -> std::result::Result<serde_json::Map<String, Value>, String> {
    with_cached(|c| {
        let (out, wrote) = update_seen_in(&mut c.db, update)?;
        if wrote {
            c.data_version = -1; // refresh cached total_bytes on next patch()
        }
        Ok(out)
    })
    .map_err(|_| "Could not save conversation review times.".into())
}

#[cfg(feature = "gui")]
fn update_seen_in(
    db: &mut Connection,
    update: impl FnOnce(&mut serde_json::Map<String, Value>),
) -> Result<(serde_json::Map<String, Value>, bool)> {
    // Evaluate `update` strictly inside the IMMEDIATE transaction so concurrent review updates never race.
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_error)?;
    let mut values = seen(&tx)?;
    let before = values.clone();
    update(&mut values);
    let wrote = values != before;
    if wrote {
        let text = pyjson::to_string(&Value::Object(values.clone()), pyjson::UNICODE);
        tx.prepare_cached("INSERT OR REPLACE INTO ui VALUES('freehand.seen',?)")
            .map_err(db_error)?
            .execute([text])
            .map_err(db_error)?;
    }
    tx.commit().map_err(db_error)?;
    Ok((values, wrote))
}

#[cfg(all(test, feature = "gui"))]
mod tests {
    use super::*;

    #[test]
    fn reviews_merge_without_reading_or_replacing_drafts_and_other_sessions() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE ui (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            INSERT INTO ui VALUES('freehand.drafts','private draft');
            INSERT INTO ui VALUES('freehand.seen','{\"a\":13}');",
        )
        .unwrap();
        update_seen_in(&mut db, |map| {
            map.insert("b".into(), json!(15));
        })
        .unwrap();
        assert_eq!(Value::Object(seen(&db).unwrap()), json!({"a":13,"b":15}));
        let text: String = db.query_row("SELECT value FROM ui WHERE key='freehand.drafts'", [], |r| r.get(0)).unwrap();
        assert_eq!(text, "private draft");
    }
}
