//! Working-directory checkpoints. Sessions in the same folder share a private Git store, never the project's
//! index, hooks or refs. File operations and updates to the per-session index are under the same cross-process lock.
mod borrowed;
mod maintain;
mod restore;
mod stage;
pub use maintain::{delete, maintain};
pub use restore::Restore;
use stage::free_space;
pub use stage::Limits;
mod turn;
pub use turn::Checkpoint;
pub(crate) use turn::{records, saving, settle, settle_all};

use crate::process::capture;
use crate::runtime::auth;
use crate::util::{self, FileLock};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);
const LIMIT: usize = 64 * 1024 * 1024;
/// A session's file history expires this long after its last checkpoint.
const RETENTION: f64 = 30. * 86400.;
const IGNORE: &str = "node_modules/\n.venv/\nvenv/\n__pycache__/\n*.pyc\n.mypy_cache/\n.pytest_cache/\n\
    .ruff_cache/\n.tox/\n.DS_Store\n";
/// How long a first command waits for the files' snapshot before it runs without one.
const TOOL_WAIT: Duration = Duration::from_secs(2);
const SKIPPED: &str = "File snapshot timed out. File changes from this turn cannot be undone.";
/// The last line of a checkpoint's message, before a JSON list of paths.
const LEFT_OUT: &str = "left out: ";
type Result<T> = std::result::Result<T, Error>;
pub type Changes = Vec<(String, String)>;

#[derive(Debug)]
pub enum Error {
    Conflict(Vec<String>),
    Disabled(String),
    Timeout,
    /// Too much for a snapshot, or too little disk space.
    Limit(String),
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict(paths) => {
                let mut shown = paths.iter().take(10).cloned().collect::<Vec<_>>().join(", ");
                if paths.len() > 10 {
                    shown += &format!(" and {} more", paths.len() - 10);
                }
                let which = if paths.len() == 1 { "it" } else { "them" };
                write!(
                    f,
                    "{shown} changed after the agent edited {which}, in the same places. \
                    Nothing was restored, so those changes are kept."
                )
            }
            Self::Timeout => write!(f, "snapshot took longer than {}s (too many files?)", TIMEOUT.as_secs()),
            Self::Disabled(text) | Self::Limit(text) | Self::Failed(text) => write!(f, "{text}"),
        }
    }
}
impl std::error::Error for Error {}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Failed(e.to_string())
    }
}

pub fn store_for(workdir: &Path) -> PathBuf {
    store_at(&auth::home(), workdir)
}

fn store_at(home: &Path, workdir: &Path) -> PathBuf {
    let path = workdir.canonicalize().unwrap_or_else(|_| workdir.to_owned());
    let hash = util::sha_hex(path.as_os_str().as_encoded_bytes());
    let name = path.file_name().unwrap_or(OsStr::new("root")).to_string_lossy();
    home.join("snapshots").join(format!("{name}-{}", &hash[..16]))
}

pub fn ignores_case(folder: &Path) -> bool {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static DEV_CACHE: OnceLock<Mutex<HashMap<u64, bool>>> = OnceLock::new();
    let dev = folder.symlink_metadata().ok().map(|m| m.dev());
    if let Some(d) = dev {
        if let Ok(guard) = DEV_CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock() {
            if let Some(&cached) = guard.get(&d) {
                return cached;
            }
        }
    }
    let result = ignores_case_uncached(folder);
    if let Some(d) = dev {
        if let Ok(mut guard) = DEV_CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock() {
            if guard.len() < 64 {
                guard.insert(d, result);
            }
        }
    }
    result
}

fn ignores_case_uncached(folder: &Path) -> bool {
    let Ok(entries) = folder.read_dir() else { return false };
    for path in entries.flatten().take(200).map(|e| e.path()).chain([folder.to_owned()]) {
        let Some(name) = path.file_name().and_then(OsStr::to_str) else { continue };
        let swapped: String = name
            .chars()
            .map(|c| {
                if c.is_lowercase() {
                    c.to_uppercase().collect::<String>()
                } else {
                    c.to_lowercase().collect::<String>()
                }
            })
            .collect();
        if name == swapped {
            continue;
        }
        let Ok(own) = path.symlink_metadata() else { continue };
        return path
            .with_file_name(swapped)
            .symlink_metadata()
            .is_ok_and(|m| m.dev() == own.dev() && m.ino() == own.ino());
    }
    false
}

/// Files, and "name/" for whole folders, that were there but not saved in a checkpoint.
struct LeftOut(std::collections::HashSet<String>);
impl LeftOut {
    fn has(&self, path: &str) -> bool {
        self.0.contains(path) || path.match_indices('/').any(|(i, _)| self.0.contains(&path[..=i]))
    }
}

#[derive(Default, Debug)]
struct State {
    disabled: Option<String>,
    permanent: bool,
    timeouts: u32,
    overwritten: Option<(String, Vec<String>)>,
}

#[derive(Clone, Debug)]
pub struct Snapshots {
    pub git_dir: PathBuf,
    pub index: PathBuf,
    pub workdir: PathBuf,
    pub limits: Limits,
    home: PathBuf,
    ignore_case: bool,
    state: Arc<Mutex<State>>,
}

fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir);
    for (k, _) in std::env::vars_os() {
        if k.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(k);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotePath=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "gc.auto=0",
            "-c",
            "user.name=freehand",
            "-c",
            "user.email=freehand@localhost",
        ]);
    cmd
}

fn run_with_input(command: &mut Command, input: &[u8]) -> Result<Output> {
    let output = capture(command, input, TIMEOUT, LIMIT + 1).map_err(|e| match e.kind() {
        io::ErrorKind::TimedOut => Error::Timeout,
        io::ErrorKind::NotFound if command.get_current_dir().is_some_and(Path::is_dir) => {
            Error::Disabled("git is not installed".into())
        }
        _ => Error::from(e),
    })?;
    if output.stdout.len() > LIMIT {
        return Err(Error::Failed("snapshot output is too large".into()));
    }
    Ok(output)
}

fn run(command: &mut Command) -> Result<Output> {
    run_with_input(command, &[])
}

fn git_text(out: Output) -> Result<String> {
    if !out.status.success() {
        let error = if out.stderr.is_empty() { out.stdout } else { out.stderr };
        return Err(Error::Failed(String::from_utf8_lossy(&error).trim().chars().take(500).collect()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn name(path: &Path) -> &str {
    path.file_name().and_then(OsStr::to_str).unwrap_or("")
}

fn check_id(id: &str) -> Result<()> {
    if !matches!(id.len(), 40 | 64) || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::Failed("invalid checkpoint ID".into()));
    }
    Ok(())
}

fn safe_path(path: &str) -> Result<()> {
    if path.is_empty()
        || !Path::new(path).components().all(|p| {
            matches!(p,Component::Normal(s) if
        !s.to_string_lossy().eq_ignore_ascii_case(".git"))
        })
    {
        return Err(Error::Failed(format!("invalid checkpoint path {path:?}")));
    }
    Ok(())
}

/// The parts of a finished turn in which only it changed files, oldest first.
fn spans(entry: &Value) -> Result<Vec<(&str, &str)>> {
    let mut from = entry["commit"].as_str().unwrap_or("");
    let mut spans = vec![];
    for pause in entry["pauses"].as_array().into_iter().flatten() {
        spans.push((from, pause[0].as_str().unwrap_or("")));
        from = pause[1].as_str().unwrap_or("");
    }
    spans.push((from, entry["end"].as_str().unwrap_or("")));
    for (from, to) in &spans {
        check_id(from)?;
        check_id(to)?;
    }
    Ok(spans)
}

pub fn entries(path: &Path) -> Vec<Value> {
    util::read_json(path).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default()
}

/// A session's list without what has expired. The time starts at the last recorded boundary, not at an undo.
fn retained(mut entries: Vec<Value>, most: usize, now: f64) -> Vec<Value> {
    let time = |e: &Value| e["end_time"].as_f64().or(e["time"].as_f64()).unwrap_or_default();
    let last = entries.iter().map(time).fold(0., f64::max);
    if last > 0. && last < now - RETENTION {
        return vec![];
    }
    entries.drain(..entries.len().saturating_sub(most));
    entries
}

impl Snapshots {
    pub fn new(session: &Path, cwd: &Path) -> Self {
        Self::at(&auth::home(), session, cwd)
    }

    pub fn at(home: &Path, session: &Path, cwd: &Path) -> Self {
        let home = home.canonicalize().unwrap_or_else(|_| home.to_owned());
        let workdir = cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned());
        let own = session.join("snapshots.git");
        let git_dir = if own.join("HEAD").is_file() { own } else { store_at(&home, &workdir) };
        let mut state = State::default();
        let user_home = util::home_dir().canonicalize().unwrap_or_else(|_| util::home_dir());
        if workdir == Path::new("/")
            || workdir == user_home
            || workdir.starts_with(&home) && !workdir.starts_with(home.join("workspaces"))
        {
            state.disabled = Some(format!("undo is off when working directly in {}", cwd.display()));
            state.permanent = true;
        }
        let ignore_case = !state.permanent && ignores_case(&workdir);
        Self {
            git_dir,
            index: session.join("snapshots.json"),
            workdir,
            limits: Limits::default(),
            home,
            ignore_case,
            state: Arc::new(Mutex::new(state)),
        }
    }

    pub fn disabled(&self) -> Option<String> {
        self.state.lock().unwrap().disabled.clone()
    }
    pub fn entries(&self) -> Vec<Value> {
        retained(entries(&self.index), self.limits.checkpoints, util::now())
    }

    /// Whether `commit` is still one of this session's checkpoints. An undo drops it, and so does its age.
    pub fn has_checkpoint(&self, commit: &str) -> bool {
        self.entries().iter().any(|entry| entry["commit"] == commit)
    }
    pub fn last(&self) -> Option<Value> {
        settle(&self.index);
        self.entries().pop()
    }

    fn lock(&self) -> Result<FileLock> {
        {
            let state = self.state.lock().unwrap();
            if state.permanent {
                return Err(Error::Disabled(state.disabled.clone().unwrap_or_default()));
            }
        }
        fs::create_dir_all(&self.git_dir)?;
        let lock = FileLock::exclusive(&self.git_dir.join("freehand.lock"))?;
        let _ = fs::remove_file(self.git_dir.join("index.lock"));
        Ok(lock)
    }

    fn cmd(&self) -> Command {
        let mut cmd = git(&self.workdir);
        if self.ignore_case {
            cmd.args(["-c", "core.ignorecase=true"]);
        }
        cmd.arg("--git-dir").arg(&self.git_dir).arg("--work-tree").arg(&self.workdir);
        cmd
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        git_text(run(self.cmd().args(args))?)
    }

    fn save(&self, mut values: Vec<Value>) -> Result<()> {
        values.drain(..values.len().saturating_sub(self.limits.checkpoints));
        util::write_json_ascii(&self.index, &Value::Array(values))?;
        Ok(())
    }

    fn init(&self) -> Result<()> {
        self.git(&["init", "-q", "--template="])?;
        let _ = self.git(&["config", "core.untrackedCache", "true"]);
        let _ = self.git(&["config", "index.threads", "true"]);
        fs::write(self.git_dir.join("workdir"), format!("{}\n", self.workdir.display()))?;
        if let Ok(out) = run(git(&self.workdir).args(["rev-parse", "--git-common-dir"])).and_then(git_text) {
            let objects = stage::objects(&self.workdir, &out);
            if let Ok(path) = objects.canonicalize() {
                if path.is_dir() && path != self.git_dir.join("objects") && !path.to_string_lossy().contains('\n') {
                    let dir = self.git_dir.join("objects/info");
                    fs::create_dir_all(&dir)?;
                    fs::write(dir.join("alternates"), format!("{}\n", path.display()))?;
                }
            }
        }
        Ok(())
    }

    /// Prepare only a cold shared store. Opening a project must not create a session or an undo point.
    pub(crate) fn warm(workdir: &Path) {
        let (workdir, home) = (workdir.to_owned(), auth::home());
        let work = move || {
            let store = Self::at(&home, &home.join("sessions/.warm"), &workdir);
            // Never scan Freehand's private state, even when a parent of its folder is trusted.
            let apart = !store.home.starts_with(&store.workdir) && !store.workdir.starts_with(&store.home);
            let cold = || !store.git_dir.join("HEAD").is_file();
            if store.disabled().is_some() || !apart || !cold() || crate::session::trust(&workdir) != Some(true) {
                return;
            }
            let _ = fs::create_dir_all(&store.git_dir);
            // A terminal, another tab or the actual first turn may already have started the scan. This is optional:
            // the first turn always makes its own attempt.
            if let Ok(Some(_lock)) = FileLock::try_exclusive(&store.git_dir.join("freehand.lock")) {
                if cold() && store.stage(true, None, store.limits.turn).is_err() {
                    // It may already hold the project's last commit, but not the files now.
                    let _ = fs::remove_file(store.git_dir.join("warm-index"));
                }
            }
        };
        let _ = std::thread::Builder::new().name("freehand-snapshot-warm".into()).spawn(work);
    }

    /// The ignored files, and as "name/" the folders ignored as a whole. A folder that only happens to hold nothing
    /// but ignored files is not named: a turn may add others there.
    fn ignored(&self) -> Result<Vec<String>> {
        let mut cmd = self.cmd();
        cmd.args(["status", "--porcelain", "-z", "--no-renames", "--untracked-files=all", "--ignored=matching"]);
        let rows = git_text(run(cmd.args(["--ignore-submodules=all", "--"]).args(self.apart()?))?)?;
        Ok(rows.split_terminator('\0').filter_map(|row| row.strip_prefix("!! ")).map(str::to_string).collect())
    }

    /// What was there at checkpoint `commit` but not saved in it; empty for a checkpoint from before this list.
    fn left_out(&self, commit: &str) -> Result<LeftOut> {
        check_id(commit)?;
        let message = self.git(&["show", "-s", "--format=%B", commit])?;
        let last = message.trim().lines().next_back().and_then(|line| line.strip_prefix(LEFT_OUT));
        Ok(LeftOut(last.and_then(|list| serde_json::from_str(list).ok()).unwrap_or_default()))
    }

    fn commit(&self, message: &str) -> Result<String> {
        self.commit_some(message, false, None, self.limits.turn).map(|(id, _)| id)
    }

    /// Save the files now, or only `paths` of them. Returns the commit and the bytes it read.
    fn commit_some(
        &self,
        message: &str,
        list_left_out: bool,
        paths: Option<&[String]>,
        budget: u64,
    ) -> Result<(String, u64)> {
        let mut staged = self.stage(false, paths, budget)?;
        let mut names = if list_left_out { self.ignored()? } else { vec![] };
        names.append(&mut staged.left_out);
        names.extend(self.private()?.into_iter().map(|path| path + "/"));
        // Two identical turns within a second still need IDs of their own.
        let mut message = format!("{} {}\n", uuid::Uuid::new_v4().simple(), message.replace('\0', ""));
        if list_left_out || !names.is_empty() {
            message += &format!("\n{LEFT_OUT}{}\n", json!(names));
        }
        let tree = self.git(&["write-tree"])?;
        // No parent: it would keep every earlier turn in this folder, of other sessions too.
        let mut commit = self.cmd();
        commit.args(["commit-tree", tree.trim()]);
        let id = git_text(run_with_input(&mut commit, message.as_bytes())?)?.trim().to_owned();
        check_id(&id)?;
        self.git(&["update-ref", &format!("{}{id}", maintain::PIN), &id])?;
        Ok((id, staged.bytes))
    }

    pub fn checkpoint(&self, label: &str) -> Option<String> {
        self.checkpoint_if(label, |_, save| save().map(|()| true))
    }

    /// `accept` gets the commit and saves it, or returns false when the turn went on without it.
    fn checkpoint_if(
        &self,
        label: &str,
        accept: impl FnOnce(&str, &mut dyn FnMut() -> Result<()>) -> Result<bool>,
    ) -> Option<String> {
        let label = label.chars().take(200).collect::<String>();
        let result = (|| -> Result<Option<String>> {
            let _lock = self.lock()?;
            let (id, bytes) = self.commit_some(&format!("before: {label}"), true, None, self.limits.turn)?;
            let saved = accept(&id, &mut || {
                let mut list = self.entries();
                let owner = name(self.index.parent().unwrap_or(Path::new("")));
                let time = util::float(util::now());
                list.push(json!({"commit":id,"label":label,"time":time,"owner":owner,"bytes":bytes}));
                self.save(list)
            })?;
            Ok(saved.then_some(id))
        })();
        let mut state = self.state.lock().unwrap();
        match result {
            Ok(None) => None,
            Ok(Some(id)) => {
                state.timeouts = 0;
                state.disabled = None;
                Some(id)
            }
            Err(e) => {
                if state.permanent {
                    return None;
                }
                state.timeouts = if matches!(e, Error::Timeout) { state.timeouts + 1 } else { 0 };
                state.permanent = matches!(e, Error::Disabled(_)) || state.timeouts >= 2;
                let when = if state.permanent { "for this session" } else { "until the next checkpoint succeeds" };
                state.disabled = Some(format!("undo is off {when}: {e}"));
                None
            }
        }
    }

    /// Close a checkpoint whose turn ran nothing: no later edit is ever this turn's.
    fn finish_unchanged(&self, commit: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut list = self.entries();
        if let Some(entry) = list.iter_mut().find(|v| v["commit"] == commit && v["end"].is_null()) {
            entry["end"] = json!(commit);
            entry["end_time"] = util::float(util::now());
            self.save(list)?;
            maintain::schedule(&self.git_dir);
        }
        Ok(())
    }

    /// The files now. The end of a turn shares the budget of its start; a later look has one of its own.
    fn capture_end(&self, commit: &str) -> Result<String> {
        let mut list = self.entries();
        let Some(at) = list.iter().position(|v| v["commit"] == commit && v["end"].is_null()) else {
            return self.commit("now");
        };
        let left = self.limits.turn.saturating_sub(list[at]["bytes"].as_u64().unwrap_or(0));
        match self.commit_some("now", false, None, left) {
            Err(e @ Error::Limit(_)) => {
                // Without its end a turn cannot be told from later edits, so it must not be offered for undo.
                list.remove(at);
                self.save(list)?;
                self.state.lock().unwrap().disabled =
                    Some(format!("undo is off until the next checkpoint succeeds: {e}"));
                Err(e)
            }
            end => end.map(|(id, _)| id),
        }
    }

    /// The files while a turn waits. Bounded like the first command's wait, so a stop never takes longer either.
    fn boundary(&self, start: &str) -> Result<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let (store, start) = (self.clone(), start.to_string());
        std::thread::Builder::new().name("freehand-snapshot-pause".into()).spawn(move || {
            let _ = tx.send(store.lock().and_then(|_lock| store.hold(&start)));
        })?;
        rx.recv_timeout(TOOL_WAIT).unwrap_or(Err(Error::Timeout))
    }

    /// Save the files now for the turn that began at `start`, from its budget. The entry names the commit at once: a
    /// question can wait for longer than cleanup spares what no session lists.
    fn hold(&self, start: &str) -> Result<String> {
        let used = |entry: &Value| entry["bytes"].as_u64().unwrap_or(0);
        let before = self.entries().iter().find(|entry| entry["commit"] == start).map_or(0, used);
        let (id, bytes) = self.commit_some("question", true, None, self.limits.turn.saturating_sub(before))?;
        let mut list = self.entries();
        if let Some(entry) = list.iter_mut().find(|entry| entry["commit"] == start) {
            entry["bytes"] = json!(before + bytes);
            let mut held = entry["held"].as_array().cloned().unwrap_or_default();
            held.push(json!(id));
            entry["held"] = json!(held);
            self.save(list)?;
        }
        Ok(id)
    }

    fn forget(&self, commit: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut list = self.entries();
        list.retain(|entry| entry["commit"] != commit);
        self.save(list)
    }

    fn finish_locked(&self, commit: &str, pauses: &[(String, String)], end: Option<String>) -> Result<String> {
        let mut list = self.entries();
        let entry = list
            .iter_mut()
            .find(|v| v["commit"] == commit)
            .ok_or_else(|| Error::Failed("unknown checkpoint".into()))?;
        if let Some(id) = entry["end"].as_str() {
            return Ok(id.into());
        }
        let id = match end {
            Some(id) => id,
            None => self.capture_end(commit)?,
        };
        if !pauses.is_empty() {
            entry["pauses"] = json!(pauses);
        }
        if let Some(entry) = entry.as_object_mut() {
            entry.shift_remove("held"); // named as a pause or the end now, or not needed
        }
        entry["end"] = json!(id);
        entry["end_time"] = util::float(util::now());
        self.save(list)?;
        maintain::schedule(&self.git_dir);
        Ok(id)
    }

    pub fn finish(&self, commit: &str) -> Result<String> {
        self.finish_turn(commit, &[], None)
    }

    fn finish_turn(&self, commit: &str, pauses: &[(String, String)], end: Option<String>) -> Result<String> {
        let _lock = self.lock()?;
        self.finish_locked(commit, pauses, end)
    }

    /// Finish a checkpoint and compute its diff under a single snapshot lock.
    fn finish_and_diff(
        &self,
        commit: &str,
        pauses: &[(String, String)],
        end: Option<String>,
    ) -> Result<(String, Value)> {
        let _lock = self.lock()?;
        let end = self.finish_locked(commit, pauses, end)?;
        let diff = self.diff_locked(commit, &end, 0, &[])?;
        Ok((end, diff))
    }

    fn pairs(&self, from: &str, to: &str, paths: &[String]) -> Result<Changes> {
        check_id(from)?;
        check_id(to)?;
        let mut cmd = self.cmd();
        cmd.args(["diff", "--name-status", "--no-renames", "-z", from, to, "--"]);
        cmd.args(paths.iter().map(|p| format!(":(literal){p}")));
        let out = git_text(run(&mut cmd)?)?;
        let mut parts = out.split_terminator('\0');
        let mut pairs = vec![];
        while let (Some(status), Some(path)) = (parts.next(), parts.next()) {
            safe_path(path)?;
            pairs.push((status.into(), path.into()));
        }
        Ok(pairs)
    }

    pub fn changes_since(&self, id: &str) -> Result<Changes> {
        settle(&self.index);
        let _lock = self.lock()?;
        self.since(id, &self.commit("now")?)
    }

    /// The changes from a checkpoint to `now`. A file the checkpoint left out is not one that was added, and one that
    /// grew past the limit is not one that was deleted.
    fn since(&self, id: &str, now: &str) -> Result<Changes> {
        self.covered(id, now, &[])
    }

    fn covered(&self, id: &str, to: &str, paths: &[String]) -> Result<Changes> {
        let mut pairs = self.pairs(id, to, paths)?;
        if !pairs.is_empty() {
            let (before, after) = (self.left_out(id)?, self.left_out(to)?);
            pairs.retain(|(status, path)| match status.as_str() {
                "A" => !before.has(path),
                "D" => !after.has(path),
                _ => true,
            });
            // A turn is shown with its own files, without those that only the person changed while it waited.
            let list = self.entries();
            let turn = list.iter().find(|e| e["commit"] == id && e["pauses"].is_array());
            if let Some(turn) = turn {
                let mut own = std::collections::HashSet::new();
                for (from, to) in spans(turn)? {
                    own.extend(self.pairs(from, to, paths)?.into_iter().map(|(_, path)| path));
                }
                // Seen from later on, what changed since the turn is part of the difference, as it is for any turn.
                let end = turn["end"].as_str().unwrap_or(to);
                if end != to {
                    own.extend(self.pairs(end, to, paths)?.into_iter().map(|(_, path)| path));
                }
                pairs.retain(|(_, path)| own.contains(path));
            }
        }
        Ok(pairs)
    }

    pub fn diff(&self, id: &str, to: Option<&str>, max_chars: usize, paths: &[String]) -> Result<Value> {
        let _lock = self.lock()?;
        let to = match to {
            Some(s) => s.to_string(),
            None => self.capture_end(id)?,
        };
        self.diff_locked(id, &to, max_chars, paths)
    }

    fn diff_locked(&self, id: &str, to: &str, max_chars: usize, paths: &[String]) -> Result<Value> {
        if id == to {
            check_id(id)?;
            return Ok(json!({"commit":id,"to":to,"files":[],"patch":"","cut":false}));
        }
        let every = self.pairs(id, to, paths)?.len();
        let status: BTreeMap<_, _> = self.covered(id, to, paths)?.into_iter().map(|(s, p)| (p, s)).collect();
        if status.is_empty() {
            return Ok(json!({"commit":id,"to":to,"files":[],"patch":"","cut":false}));
        }
        // Name the files only where some are not to be shown: there can be too many for one command line.
        let named: Vec<String> = if status.len() < every { status.keys().cloned().collect() } else { paths.to_vec() };
        let get = |args: &[&str]| -> Result<String> {
            let mut text = String::new();
            for some in named.chunks(150).chain(named.is_empty().then_some(&[][..])) {
                let mut cmd = self.cmd();
                cmd.args(["diff", "--no-renames", "--no-ext-diff", "--no-textconv"]).args(args).args([id, to, "--"]);
                cmd.args(some.iter().map(|p| format!(":(literal){p}")));
                text += &git_text(run(&mut cmd)?)?;
            }
            Ok(text)
        };
        // A tool often writes LF into a CRLF checkout. Show the edited lines, not a rewrite of the file. Where ignoring
        // the CR would hide a changed file entirely, keep the exact diff instead.
        let mut exact: &[&str] = &["--ignore-cr-at-eol"];
        let mut stats = get(&["--numstat", "-z", "--ignore-cr-at-eol"])?;
        if stats.matches('\0').count() != status.len() {
            exact = &[];
            stats = get(&["--numstat", "-z"])?;
        }
        let mut files = vec![];
        for row in stats.split_terminator('\0') {
            let mut parts = row.splitn(3, '\t');
            if let (Some(a), Some(d), Some(p)) = (parts.next(), parts.next(), parts.next()) {
                let status = status.get(p).map(String::as_str).unwrap_or("M");
                files.push(json!({"path":p,"status":status,"binary":a=="-",
                    "added":a.parse::<usize>().unwrap_or(0),"deleted":d.parse::<usize>().unwrap_or(0)}));
            }
        }
        let (patch, cut) = if max_chars == 0 {
            (String::new(), false)
        } else {
            let mut text = get(&[&["--no-color", "--unified=3"], exact].concat())?;
            let cut = if let Some((idx, _)) = text.char_indices().nth(max_chars) {
                text.truncate(idx);
                true
            } else {
                false
            };
            (text, cut)
        };
        Ok(json!({"commit":id,"to":to,"files":files,"patch":patch,"cut":cut}))
    }
}
