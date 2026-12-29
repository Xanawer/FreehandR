//! Working-directory checkpoints. Sessions in the same folder share a private Git store, never the project's
//! index, hooks or refs. File operations and updates to the per-session index are under the same cross-process lock.
mod restore;
pub use restore::Restore;
mod turn;
pub use turn::Checkpoint;
pub(crate) use turn::{settle, settle_all};

use crate::process::capture;
use crate::runtime::auth;
use crate::util::{self, FileLock};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);
const LIMIT: usize = 64 * 1024 * 1024;
const LARGE: u64 = 1024 * 1024;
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
            Self::Disabled(text) | Self::Failed(text) => write!(f, "{text}"),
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

fn literal(path: &str) -> Result<String> {
    if path.contains(['\n', '\r']) {
        return Err(Error::Failed("cannot exclude a filename with a line break".into()));
    }
    let mut escaped = String::new();
    for (i, ch) in path.char_indices() {
        if "*?[]\\!#".contains(ch) || (ch == ' ' && i + 1 == path.len()) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    Ok(escaped)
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
            home,
            ignore_case,
            state: Arc::new(Mutex::new(state)),
        }
    }

    pub fn disabled(&self) -> Option<String> {
        self.state.lock().unwrap().disabled.clone()
    }
    pub fn entries(&self) -> Vec<Value> {
        entries(&self.index)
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

    fn save(&self, values: Vec<Value>) -> Result<()> {
        util::write_json_ascii(&self.index, &Value::Array(values))?;
        Ok(())
    }

    fn init(&self) -> Result<()> {
        self.git(&["init", "-q", "--template="])?;
        let info = self.git_dir.join("info");
        fs::create_dir_all(&info)?;
        let mut exclude = OpenOptions::new().create(true).append(true).open(info.join("exclude"))?;
        exclude.write_all(IGNORE.as_bytes())?;
        for path in [&self.home, &self.git_dir] {
            if let Ok(path) = path.strip_prefix(&self.workdir) {
                writeln!(exclude, "/{}/", literal(&path.to_string_lossy())?)?;
            }
        }
        fs::write(self.git_dir.join("workdir"), format!("{}\n", self.workdir.display()))?;
        if let Ok(out) = run(git(&self.workdir).args(["rev-parse", "--git-common-dir"])).and_then(git_text) {
            let objects = self.workdir.join(out.trim()).join("objects");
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

    /// Fast read of `<git_dir>/HEAD` + loose ref to skip spawning `git rev-parse HEAD` after every commit.
    fn read_head_oid(&self) -> Option<String> {
        let head = fs::read_to_string(self.git_dir.join("HEAD")).ok()?;
        let head = head.trim();
        let oid = if let Some(ref_path) = head.strip_prefix("ref: ") {
            fs::read_to_string(self.git_dir.join(ref_path)).ok()?.trim().to_owned()
        } else {
            head.to_owned()
        };
        check_id(&oid).ok().map(|()| oid)
    }

    /// Bring the index up to the files now. Returns the nested repositories it had to skip. `warm` fills a separate
    /// index ahead of the first turn: only a real turn may exclude a large file for good, it might still shrink.
    fn stage(&self, warm: bool) -> Result<Vec<String>> {
        if !self.git_dir.join("HEAD").is_file() {
            self.init()?;
        }
        let cached = self.git_dir.join("warm-index");
        let reused = !warm && cached.is_file() && self.reuse(&cached);
        let cmd = || {
            let mut cmd = self.cmd();
            if warm {
                cmd.env("GIT_INDEX_FILE", &cached);
            }
            cmd
        };
        let mut add = cmd();
        add.args(["add", "-A", "--", "."]);
        let mut list = cmd();
        list.args(["ls-files", "--others", "--exclude-standard", "-z"]);
        if reused {
            list.arg("--modified");
        }
        list.args(["--", "."]);
        for path in [&self.home, &self.git_dir] {
            if let Ok(rel) = path.strip_prefix(&self.workdir) {
                // Without an escape in the first component Git treats an ignored directory as an
                // explicit add. Keep the exclusion effective even if .gitignore unignores the files.
                let rel = rel.to_str().ok_or_else(|| Error::Failed("cannot exclude a non-UTF-8 folder".into()))?;
                let pattern = literal(rel)?;
                let escape = if pattern.starts_with('\\') { "" } else { "\\" };
                let exclude = format!(":(exclude,glob){escape}{pattern}/**");
                list.arg(&exclude);
                add.arg(exclude);
            }
        }
        let listing = run(&mut list)?;
        if !listing.status.success() {
            return git_text(listing).map(|_| vec![]);
        }
        let names = std::str::from_utf8(&listing.stdout)
            .map_err(|_| Error::Failed("the work folder contains non-UTF-8 filenames".into()))?;
        let (mut big, mut grown, mut skipped) = (String::new(), vec![], vec![]);
        for path in names.split_terminator('\0') {
            let full = self.workdir.join(path);
            if path.ends_with('/') {
                let exists =
                    run(git(&full).args(["rev-parse", "--verify", "-q", "HEAD"])).is_ok_and(|out| out.status.success());
                if !exists {
                    add.arg(format!(":(exclude,literal){}", path.trim_end_matches('/')));
                    skipped.push(path.to_string());
                }
            } else if full.symlink_metadata().is_ok_and(|meta| meta.len() > LARGE) {
                if warm {
                    add.arg(format!(":(exclude,literal){path}"));
                    continue;
                }
                big += &format!("/{}\n", literal(path)?);
                grown.push(path);
            }
        }
        if reused && !grown.is_empty() {
            // A file staged ahead of the turn may have grown past the limit since.
            self.unstage(&(grown.join("\0") + "\0"))?;
        }
        if !big.is_empty() {
            let path = self.git_dir.join("info/exclude");
            OpenOptions::new().append(true).create(true).open(path)?.write_all(big.as_bytes())?;
        }
        git_text(run(&mut add)?)?;
        Ok(skipped)
    }

    fn unstage(&self, paths: &str) -> Result<String> {
        let mut cmd = self.cmd();
        cmd.args(["update-index", "--force-remove", "-z", "--stdin"]);
        git_text(run_with_input(&mut cmd, paths.as_bytes())?)
    }

    /// `git add` refreshes edited files itself. Only newly ignored files must leave the index made ahead.
    fn reuse(&self, cached: &Path) -> bool {
        let taken = fs::rename(cached, self.git_dir.join("index")).is_ok();
        taken
            && self
                .git(&["ls-files", "--cached", "--ignored", "--exclude-standard", "-z"])
                .and_then(|ignored| if ignored.is_empty() { Ok(ignored) } else { self.unstage(&ignored) })
                .is_ok()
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
                if cold() {
                    let _ = store.stage(true);
                }
            }
        };
        let _ = std::thread::Builder::new().name("freehand-snapshot-warm".into()).spawn(work);
    }

    /// The ignored files, and as "name/" the folders ignored as a whole. A folder that only happens to hold nothing
    /// but ignored files is not named: a turn may add others there.
    fn ignored(&self) -> Result<Vec<String>> {
        let rows = self.git(&[
            "status",
            "--porcelain",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignored=matching",
            "--ignore-submodules=all",
        ])?;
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
        self.commit_listing(message, false)
    }

    fn commit_listing(&self, message: &str, list_left_out: bool) -> Result<String> {
        let mut skipped = self.stage(false)?;
        let mut message = message.replace('\0', "");
        if list_left_out {
            let mut names = self.ignored()?;
            names.append(&mut skipped);
            message += &format!("\n\n{LEFT_OUT}{}", json!(names));
        }
        let mut commit = self.cmd();
        commit.args(["commit", "-q", "--allow-empty", "--no-verify", "-F", "-"]);
        git_text(run_with_input(&mut commit, message.as_bytes())?)?;
        let id = match self.read_head_oid() {
            Some(oid) => oid,
            None => {
                let oid = self.git(&["rev-parse", "HEAD"])?.trim().to_owned();
                check_id(&oid)?;
                oid
            }
        };
        Ok(id)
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
            let id = self.commit_listing(&format!("before: {label}"), true)?;
            let saved = accept(&id, &mut || {
                let mut list = self.entries();
                let owner = name(self.index.parent().unwrap_or(Path::new("")));
                list.push(json!({"commit":id,"label":label,"time":util::float(util::now()),"owner":owner}));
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
        }
        Ok(())
    }

    /// The files while a turn waits, or None once the person has stopped it. Bounded like the first command's wait.
    fn boundary(&self, stopped: &dyn Fn() -> bool) -> Result<Option<String>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let store = self.clone();
        std::thread::Builder::new().name("freehand-snapshot-pause".into()).spawn(move || {
            let _ = tx.send(store.lock().and_then(|_lock| store.commit_listing("question", true)));
        })?;
        let end = std::time::Instant::now() + TOOL_WAIT;
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(id) => return id.map(Some),
                Err(_) if stopped() => return Ok(None),
                Err(_) if std::time::Instant::now() >= end => return Err(Error::Timeout),
                Err(_) => {}
            }
        }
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
            None => self.commit("now")?,
        };
        if !pauses.is_empty() {
            entry["pauses"] = json!(pauses);
        }
        entry["end"] = json!(id);
        entry["end_time"] = util::float(util::now());
        self.save(list)?;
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

    /// The changes from a checkpoint to `now`. A file the checkpoint left out is not one that was added.
    fn since(&self, id: &str, now: &str) -> Result<Changes> {
        self.covered(id, now, &[])
    }

    fn covered(&self, id: &str, to: &str, paths: &[String]) -> Result<Changes> {
        let mut pairs = self.pairs(id, to, paths)?;
        if !pairs.is_empty() {
            let before = self.left_out(id)?;
            pairs.retain(|(status, path)| status != "A" || !before.has(path));
            // A turn is shown with its own files, without those that only the person changed while it waited.
            let list = self.entries();
            let turn = list.iter().find(|e| e["commit"] == id && e["end"] == to && e["pauses"].is_array());
            if let Some(turn) = turn {
                let mut own = std::collections::HashSet::new();
                for (from, to) in spans(turn)? {
                    own.extend(self.pairs(from, to, paths)?.into_iter().map(|(_, path)| path));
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
            None => self.commit("now")?,
        };
        self.diff_locked(id, &to, max_chars, paths)
    }

    fn diff_locked(&self, id: &str, to: &str, max_chars: usize, paths: &[String]) -> Result<Value> {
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
