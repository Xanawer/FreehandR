//! FreehandR-only preferences. Neither project files, session configs nor a model connection can select a helper.
use super::auth;
use crate::util::{self, FileLock, Obj};
use serde_json::{json, Value};
use std::fs::File;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

const LOCK: &str = "freehandr-tuning.lock";

#[derive(Clone, Copy, Default)]
pub(crate) struct Tuning {
    pub rtk: bool,
    pub pxpipe: bool,
    pub telemetry: bool,
}

fn read_tuning() -> Result<Tuning, String> {
    use std::sync::{Mutex, OnceLock};
    type TuningCache = Option<(PathBuf, util::FileStamp, Tuning)>;
    static CACHE: OnceLock<Mutex<TuningCache>> = OnceLock::new();
    let path = auth::home().join("freehandr-tuning.json");
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Tuning { rtk: false, pxpipe: false, telemetry: true });
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let stamp = util::FileStamp::of(&meta);
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Some(st) = stamp {
        if let Ok(guard) = cache.lock() {
            if let Some((cp, cs, tuning)) = guard.as_ref() {
                if *cp == path && *cs == st {
                    return Ok(*tuning);
                }
            }
        }
    }
    let data = util::read_json_or(&path, json!({})).map_err(|e| format!("{}: {e}", path.display()))?;
    let Value::Object(data) = data else { return Err(format!("{} must hold an object", path.display())) };
    for key in ["rtk", "pxpipe", "telemetry"] {
        if data.get(key).is_some_and(|v| !v.is_boolean()) {
            return Err(format!("{}: {key} must be true or false", path.display()));
        }
    }
    let tuning = Tuning {
        rtk: data.get("rtk").is_some_and(|v| v == true),
        telemetry: data.get("telemetry").is_none_or(|v| v == true),
        pxpipe: data.get("pxpipe").is_some_and(|v| v == true),
    };
    if let Some(st) = stamp {
        if let Ok(mut guard) = cache.lock() {
            *guard = Some((path, st, tuning));
        }
    }
    Ok(tuning)
}

fn read() -> Result<Obj, String> {
    let path = auth::home().join("freehandr-tuning.json");
    match std::fs::metadata(&path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Obj::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    let data = util::read_json_or(&path, json!({})).map_err(|e| format!("{}: {e}", path.display()))?;
    let Value::Object(data) = data else { return Err(format!("{} must hold an object", path.display())) };
    for key in ["rtk", "pxpipe", "telemetry"] {
        if data.get(key).is_some_and(|v| !v.is_boolean()) {
            return Err(format!("{}: {key} must be true or false", path.display()));
        }
    }
    Ok(data)
}

impl Tuning {
    pub fn load() -> Result<Self, String> {
        read_tuning()
    }

    // A model response can arrive long after the user switched recording off. Check again at commit
    // time, under the same lock as save(). Don't hold it during the request or wait for a settings writer.
    pub(super) fn recording_guard() -> Option<File> {
        let lock = File::options()
            .read(true)
            .append(true)
            .create(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(auth::home().join(LOCK))
            .ok()?;
        lock.try_lock_shared().ok()?;
        Self::load().ok()?.telemetry.then_some(lock)
    }

    pub fn save(rtk: Option<bool>, pxpipe: Option<bool>, telemetry: Option<bool>) -> Result<(), String> {
        let home = auth::home();
        let _lock = FileLock::exclusive(&home.join(LOCK)).map_err(|e| e.to_string())?;
        let mut data = read()?;
        for (key, value) in [("rtk", rtk), ("pxpipe", pxpipe), ("telemetry", telemetry)] {
            if let Some(on) = value {
                data.insert(key.into(), json!(on));
            }
        }
        util::write_json(&home.join("freehandr-tuning.json"), &Value::Object(data)).map_err(|e| e.to_string())?;
        Ok(())
    }
}

// Finder does not inherit shell PATH. In a custom home, never fall through to the user's normal helpers.
pub(super) fn rtk_bin() -> Option<PathBuf> {
    let home = auth::home();
    let user = util::home_dir();
    let local = home.join("rtk");
    let paths = [
        user.join(".local/bin/rtk"),
        user.join(".cargo/bin/rtk"),
        PathBuf::from("/opt/homebrew/bin/rtk"),
        PathBuf::from("/usr/local/bin/rtk"),
        PathBuf::from("/usr/bin/rtk"),
    ];
    let bin = if home == user.join(".freehand") && !local.is_symlink() && !local.exists() {
        paths.into_iter().find(|p| p.is_file())?
    } else {
        local
    };
    let meta = bin.metadata().ok()?;
    (bin.is_absolute() && meta.is_file() && meta.permissions().mode() & 0o111 != 0).then_some(bin)
}

pub(super) fn pxpipe_socket() -> Option<PathBuf> {
    let home = auth::home();
    let path = if home == util::home_dir().join(".freehand") {
        util::home_dir().join(".pxpipe/freehandr/receipts-v5.sock")
    } else {
        home.join("receipts-v5.sock")
    };
    (path.is_absolute() && path.symlink_metadata().ok()?.file_type().is_socket()).then_some(path)
}

pub(crate) fn rtk_status() -> &'static str {
    if rtk_bin().is_some() {
        "RTK found"
    } else {
        "RTK not found"
    }
}

pub(crate) fn pxpipe_status() -> &'static str {
    if pxpipe_socket().is_some() {
        "v5 socket found"
    } else {
        "v5 socket not found"
    }
}

/// Run only on explicit request. Never execute disabled helpers or count the probes as usage.
pub(crate) fn probe(rtk: bool) -> Result<(), &'static str> {
    use super::telemetry::Outcome;
    let test = if rtk { super::rtk::probe() } else { super::providers::responses::probe_pxpipe() };
    test.map_err(|reason| match reason {
        Outcome::Failed(reason) => reason,
        _ => "no compression",
    })
}
