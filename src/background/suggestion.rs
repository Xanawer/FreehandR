//! A turn has a single suggestion attempt across browsers, native windows and process restarts.
//! Persist the attempt under the session directory lock before starting a potentially billed request.
use super::{context, predict, Shared, TIMEOUT};
use crate::{
    control,
    util::{self, s, FileLock, Obj},
};
use serde_json::{json, Value};
use std::io;
use std::path::Path;
use std::sync::{mpsc, Arc};

pub(crate) fn journal_size(dir: &Path) -> u64 {
    dir.join("log/journal.jsonl").metadata().map_or(0, |m| m.len())
}

pub(crate) fn result(turn: &str, status: &str, text: &str) -> Value {
    json!({"turn":turn,"status":status,"text":text})
}

pub(crate) fn turn_id(dir: &Path) -> Value {
    let marker = control::outcome(dir);
    if matches!(s(&marker, "outcome"), "replied" | "done") {
        marker["turn_id"].clone()
    } else {
        Value::Null
    }
}

pub(crate) fn invalidate(dir: &Path, expected: Option<&Value>) {
    let Ok(_guard) = FileLock::directory(dir) else { return };
    let path = dir.join(".state/workbench.json");
    if let Ok(mut marker) = util::read_json(&path) {
        if expected.is_none_or(|id| marker["turn_id"] == *id) {
            if let Some(obj) = marker.as_object_mut() {
                obj.remove("turn_id");
                let _ = util::write_json(&path, &marker);
            }
        }
    }
}

fn stored(dir: &Path) -> Value {
    util::read_json(&dir.join(".state/suggestion.json")).unwrap_or_default()
}

fn save(dir: &Path, value: &Value) -> io::Result<()> {
    util::write_json(&dir.join(".state/suggestion.json"), value).map(|_| ())
}

/// Explicit dismissal also prevents a request that has not reached the server yet.
pub(crate) fn cancel(dir: &Path, turn: &str, explicit: bool) -> io::Result<Value> {
    let _guard = FileLock::directory(dir)?;
    let saved = stored(dir);
    if explicit && turn_id(dir) != turn {
        return Ok(result(turn, "stale", ""));
    }
    let answer = result(turn, "cancelled", "");
    if explicit || saved["turn"] == turn && saved["status"] == "pending" {
        save(dir, &answer)?;
    }
    Ok(answer)
}

/// None means the caller owns a new attempt. Never repeat a pending attempt from another window.
pub(crate) fn claim(dir: &Path, turn: &str, running: bool) -> io::Result<Option<Value>> {
    let _guard = FileLock::directory(dir)?;
    if turn.is_empty() || turn_id(dir) != turn {
        return Ok(Some(result(turn, "stale", "")));
    }
    if !enabled(dir) {
        return Ok(Some(result(turn, "disabled", "")));
    }
    let saved = stored(dir);
    if saved["turn"] == turn {
        if saved["status"] == "pending" && !running {
            return Ok(Some(result(turn, "cancelled", "")));
        }
        return Ok(Some(saved));
    }
    save(dir, &result(turn, "pending", ""))?;
    Ok(None)
}

fn enabled(dir: &Path) -> bool {
    !FileLock::held(&dir.join(".state/session.lock"))
        && crate::session::conversation_settings()
            .and_then(|all| all.into_iter().find(|(key, _)| *key == "next_question"))
            .map_or_else(
                || util::read_json(&dir.join("config.json")).is_ok_and(|v| v["next_question"] == true),
                |(_, on)| on,
            )
}

pub(crate) fn launch(
    dir: &Path,
    turn: &str,
    cfg: Obj,
    shared: Arc<Shared>,
    publish: impl FnOnce(&Arc<Shared>, Option<String>) + Send + 'static,
) -> io::Result<()> {
    let size = journal_size(dir);
    if turn_id(dir) != turn || !enabled(dir) {
        return Err(io::Error::other("The conversation changed."));
    }
    let dir = dir.to_path_buf();
    let turn = turn.to_owned();
    std::thread::Builder::new().name("freehand-suggestion".into()).spawn(move || {
        let text = context(&crate::export::active_messages(&dir));
        if size != journal_size(&dir) || turn_id(&dir) != turn || !enabled(&dir) || shared.is_cancelled() {
            publish(&shared, None);
            return;
        }
        let (done, wait) = mpsc::channel();
        let signal = shared.clone();
        let timer = std::thread::Builder::new().name("freehand-suggestion-timeout".into()).spawn(move || {
            if matches!(wait.recv_timeout(TIMEOUT), Err(mpsc::RecvTimeoutError::Timeout)) {
                signal.cancel();
            }
        });
        let reply = timer.ok().and_then(|_| predict(cfg, &text, shared.clone()));
        let _ = done.send(());
        publish(&shared, reply);
    })?;
    Ok(())
}

pub(crate) fn finish(
    dir: &Path,
    turn: &str,
    shared: &Shared,
    reply: Option<String>,
    size: u64,
    active: bool,
) -> Option<Value> {
    let _guard = FileLock::directory(dir).ok()?;
    let saved = stored(dir);
    if saved["turn"] != turn || saved["status"] != "pending" {
        return None;
    }
    let current = active && turn_id(dir) == turn && enabled(dir) && journal_size(dir) == size;
    let mut data = match reply {
        _ if shared.is_cancelled() || !current => result(turn, "cancelled", ""),
        Some(text) if !text.is_empty() => result(turn, "ready", &text),
        Some(_) => result(turn, "empty", ""),
        None => result(turn, "failed", ""),
    };
    if save(dir, &data).is_err() {
        data = result(turn, "failed", "");
    }
    current.then_some(data)
}
