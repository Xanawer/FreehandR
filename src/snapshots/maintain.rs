//! Collect only what no session in a shared snapshot store still needs.
use super::{check_id, free_space, git_text, retained, run_with_input, store_at, Error, Result, Snapshots, RETENTION};
use crate::util::{self, FileLock};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const DAY: f64 = 86400.;
/// Each checkpoint has a reference of its own, so that one can go without the others.
pub(super) const PIN: &str = "refs/freehand/";
/// The files as they were before something overwrote them. Only the program that can put them back knows these, so they
/// have a place of their own and expire by age alone.
pub(super) const RECOVERY: &str = "refs/freehand-recovery/";

fn older(path: &Path, than: f64) -> bool {
    let changed = path.symlink_metadata().and_then(|m| m.modified()).ok();
    let changed = changed.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    changed.is_some_and(|t| t.as_secs_f64() < than)
}

/// A folder's entries, none if it does not exist. A link, or anything that cannot be read, is an error: what is not
/// seen must not be taken for absent.
fn within(path: &Path) -> io::Result<Vec<PathBuf>> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(vec![]),
        Ok(meta) if meta.is_dir() => path.read_dir()?.map(|entry| entry.map(|e| e.path())).collect(),
        Ok(_) => Err(io::Error::other(format!("{} is not a folder of its own", path.display()))),
        Err(e) => Err(e),
    }
}

/// Git follows links in its own storage, and a repack deletes what it replaced: through a link that can be the packs of
/// the project. So nothing in the store may be one, and Git must agree on where the storage is.
fn check_storage(repo: &Path, store: &Snapshots) -> Result<()> {
    let own = |path: &Path| failed(format!("{} is outside the store", path.display()));
    let mut folders = vec![repo.to_owned()];
    while let Some(folder) = folders.pop() {
        for path in within(&folder)? {
            // Copies of the working files, left by a stopped process. Git does not look there.
            if folder == repo && path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("stage-")) {
                continue;
            }
            let kind = path.symlink_metadata()?;
            if kind.is_dir() {
                folders.push(path);
            } else if !kind.is_file() {
                return Err(own(&path));
            }
        }
    }
    if repo.join("commondir").exists() {
        return Err(own(&repo.join("commondir")));
    }
    let real = repo.canonicalize()?;
    for name in ["objects", "objects/pack", "refs", "packed-refs", "index"] {
        let path = store.git(&["rev-parse", "--git-path", name])?;
        let path = store.workdir.join(path.trim_end_matches('\n'));
        // The parent, for a file that does not exist yet.
        let place = if path.exists() { path.canonicalize()? } else { path.parent().unwrap_or(&path).canonicalize()? };
        if !place.starts_with(&real) {
            return Err(own(&path));
        }
    }
    Ok(())
}

fn failed(text: impl Into<String>) -> Error {
    Error::Failed(text.into())
}

/// The commits some session still lists. Anything that cannot be read, or be told apart, stops the collection instead
/// of being guessed at.
fn live(home: &Path, store: &Snapshots, now: f64) -> Result<BTreeSet<String>> {
    let mut live = BTreeSet::new();
    // A session can be moved to the trash, or back, while this looks.
    for name in ["sessions", "trash", "sessions"] {
        for dir in within(&home.join(name))? {
            let kind = match dir.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                kind => kind?,
            };
            if kind.is_symlink() {
                return Err(failed(format!("{} is a link", dir.display())));
            }
            if !kind.is_dir() {
                continue;
            }
            let index = dir.join("snapshots.json");
            match index.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(failed(format!("{}: {e}", index.display()))),
                Ok(meta) if !meta.is_file() => return Err(failed(format!("{} is not a file", index.display()))),
                Ok(_) => {}
            }
            let config = dir.join("config.json");
            if !config.symlink_metadata()?.is_file() {
                return Err(failed(format!("{} is not a file", config.display())));
            }
            let config = util::read_json(&config).map_err(|e| failed(e.to_string()))?;
            let work = config["workdir"].as_str().ok_or_else(|| failed("a session without its folder"))?;
            // A folder that cannot be found now can still be this one, by another name. What such a session lists is
            // kept if it is in this store.
            if Path::new(work).is_absolute() && Path::new(work).canonicalize().is_ok_and(|path| path != store.workdir) {
                continue;
            }
            if dir.join("snapshots.git/HEAD").try_exists()? {
                continue;
            }
            let entries = util::read_json(&index).map_err(|e| failed(e.to_string()))?;
            let mut entries = entries.as_array().cloned().ok_or_else(|| failed("unreadable checkpoints"))?;
            // A session in the trash can come back, and a turn can wait for its answer for any time.
            let lock = dir.join(".state/session.lock");
            let running = || FileLock::probe(&lock).map_err(|e| failed(format!("{}: {e}", lock.display())));
            if name == "sessions" && !running()? {
                entries = retained(entries, store.limits.checkpoints, now);
            }
            for entry in entries {
                let start = entry["commit"].as_str().ok_or_else(|| failed("a checkpoint without its commit"))?;
                // A turn also needs the files as they were around its questions.
                let pauses = entry["pauses"].as_array().into_iter().flatten().filter_map(|pause| pause.as_array());
                let held = entry["held"].as_array().into_iter().chain(pauses).flatten().filter_map(|id| id.as_str());
                for id in [Some(start), entry["end"].as_str()].into_iter().flatten().chain(held) {
                    check_id(id)?;
                    live.insert(id.to_string());
                }
            }
        }
    }
    Ok(live)
}

/// Those of `ids` that are in the store.
fn present(store: &Snapshots, ids: &BTreeSet<String>) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let names: String = ids.iter().map(|id| format!("{id}\n")).collect();
    let mut cmd = store.cmd();
    cmd.args(["cat-file", "--batch-check=%(objectname) %(objecttype)"]);
    let found = git_text(run_with_input(&mut cmd, names.as_bytes())?)?;
    Ok(found.lines().filter_map(|line| line.strip_suffix(" commit")).map(str::to_string).collect())
}

/// What a process that was stopped left behind.
fn leftovers(repo: &Path, cutoff: f64) -> io::Result<Vec<PathBuf>> {
    let name = |path: &Path| path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let mut found = vec![];
    for dir in within(&repo.join("objects"))? {
        if name(&dir).len() == 2 && name(&dir).bytes().all(|c| c.is_ascii_hexdigit()) {
            found.extend(within(&dir)?.into_iter().filter(|p| name(p).starts_with("tmp_obj_") && p.is_file()));
        }
    }
    found.extend(within(repo)?.into_iter().filter(|p| name(p).starts_with("stage-") && p.is_dir()));
    found.retain(|path| !path.is_symlink() && older(path, cutoff));
    Ok(found)
}

pub fn delete(path: &Path) -> io::Result<()> {
    if path.is_dir() && !path.is_symlink() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Clean one store and say what was done. Never a project's own repository. Recent objects stay, even without a
/// reference. `remove` gets each leftover file with its name for a report.
pub fn maintain(
    repo: &Path,
    dry: bool,
    now: f64,
    remove: &mut dyn FnMut(&Path, &str) -> io::Result<()>,
) -> Vec<String> {
    let name = repo.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let mut done = vec![];
    if let Err(e) = clean(repo, &name, dry, now, remove, &mut done) {
        done.push(format!("skipped snapshot maintenance for {name}: {e}"));
    }
    done
}

fn clean(
    repo: &Path,
    name: &str,
    dry: bool,
    now: f64,
    remove: &mut dyn FnMut(&Path, &str) -> io::Result<()>,
    done: &mut Vec<String>,
) -> Result<()> {
    let Some(root) = repo.parent() else { return Ok(()) };
    let Some(home) = root.parent() else { return Ok(()) };
    let own = ["workdir", "HEAD", "objects", "refs", "freehand.lock"].map(|name| repo.join(name));
    if root.is_symlink() || repo.is_symlink() || own.iter().any(|path| path.is_symlink()) {
        return Ok(());
    }
    let Ok(work) = fs::read_to_string(repo.join("workdir")) else { return Ok(()) };
    let work = Path::new(work.trim_end_matches(['\r', '\n']));
    if store_at(home, work) != repo || !work.is_dir() || !repo.join("HEAD").is_file() {
        return Ok(());
    }
    let lock = repo.join("freehand.lock");
    if dry && !lock.exists() {
        return Ok(());
    }
    let _guard = FileLock::try_exclusive(&lock)?.ok_or_else(|| failed("it is in use"))?;
    if !dry {
        let _ = fs::remove_file(repo.join("index.lock"));
    }
    let mut store = Snapshots::at(home, &home.join("sessions/.maintain"), work);
    store.git_dir = repo.to_owned();
    check_storage(repo, &store)?;
    let cutoff = now - DAY;
    for path in leftovers(repo, cutoff)? {
        let short = path.strip_prefix(repo).unwrap_or(&path).display();
        remove(&path, &format!("snapshots/{name}/{short} (stale temporary data)"))?;
    }

    let mut live = live(home, &store, now)?;
    let active = !live.is_empty();
    let mut needed = live.clone();
    let mut updates = String::new();
    let mut unused = 0;
    for row in store.git(&["for-each-ref", "--format=%(refname) %(objectname) %(committerdate:unix)", PIN])?.lines() {
        let mut row = row.split(' ');
        let (Some(pin), Some(id), Some(time)) = (row.next(), row.next(), row.next()) else { continue };
        let old = time.parse::<f64>().is_ok_and(|time| time < cutoff);
        if !live.remove(id) && old && pin.strip_prefix(PIN) == Some(id) {
            updates += &format!("delete {pin}\0{id}\0");
            unused += 1;
        }
    }
    let kept = store.git(&["for-each-ref", "--format=%(refname) %(objectname) %(committerdate:unix)", RECOVERY])?;
    for row in kept.lines() {
        let mut row = row.split(' ');
        let (Some(name), Some(id), Some(time)) = (row.next(), row.next(), row.next()) else { continue };
        if time.parse::<f64>().is_ok_and(|time| time < now - RETENTION) {
            updates += &format!("delete {name}\0{id}\0");
            unused += 1;
        } else {
            needed.insert(id.to_string());
        }
    }
    if unused > 0 {
        done.push(format!("{name}: {unused} unused snapshot references"));
    }
    // Older versions put every snapshot on one branch, which keeps them all. Never touch a branch that someone else
    // committed to.
    let head = store.git(&["symbolic-ref", "-q", "HEAD"]).unwrap_or_default();
    let head = head.trim();
    if head.starts_with("refs/heads/") {
        let tip = store.git(&["show", "-s", "--format=%H %ct %ce", "HEAD"]).unwrap_or_default();
        if let [id, time, "freehand@localhost"] = tip.split_whitespace().collect::<Vec<_>>()[..] {
            if time.parse::<f64>().is_ok_and(|time| time < cutoff) {
                done.push(format!("{name}: replace the old snapshot chain with a reference per checkpoint"));
                updates += &format!("delete {head}\0{id}\0");
            }
        }
    }
    if dry {
        return Ok(());
    }
    // In the same transaction, so that a checkpoint of the old chain is never without a reference.
    updates.extend(present(&store, &live)?.iter().map(|id| format!("update {PIN}{id}\0{id}\0\0")));
    if !updates.is_empty() {
        git_text(run_with_input(store.cmd().args(["update-ref", "--stdin", "-z"]), updates.as_bytes())?)?;
    }
    if !active {
        // Git keeps what an index names, even after the last checkpoint is gone.
        for index in ["index", "warm-index"].map(|name| repo.join(name)) {
            if index.is_file() && older(&index, cutoff) {
                fs::remove_file(index)?;
            }
        }
    }
    if free_space(repo)? > store.limits.free + store.limits.turn {
        store.keep_live(&needed)?;
        let pack = ["-c", "pack.threads=2", "-c", "pack.windowMemory=64m"];
        store.git(&[&pack[..], &["gc", "--quiet", "--prune=1.day.ago"]].concat())?;
    }
    Ok(())
}

/// At most one sweep of the idle stores a day, in the background. A busy folder is skipped.
pub(super) fn schedule(repo: &Path) {
    let Some(root) = repo.parent().filter(|root| root.ends_with("snapshots") && !root.is_symlink()) else { return };
    let (marker, now) = (root.join(".last-maintenance"), util::now());
    if marker.is_symlink() || marker.exists() && !older(&marker, now - DAY) || fs::write(&marker, "").is_err() {
        return;
    }
    let root = root.to_owned();
    let work = move || {
        for repo in within(&root).unwrap_or_default() {
            if !repo.is_symlink() && older(&repo.join("workdir"), now - DAY) {
                maintain(&repo, false, now, &mut |path, _| delete(path));
            }
        }
    };
    let _ = std::thread::Builder::new().name("freehand-snapshot-gc".into()).spawn(work);
}
