//! Working-directory checkpoints. Sessions in the same folder share a private Git store, never the project's
//! index, hooks or refs. File operations and updates to the per-session index are under the same cross-process lock.
mod restore;
pub use restore::Restore;
mod turn;
pub use turn::Checkpoint;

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

    fn commit(&self, message: &str) -> Result<String> {
        if !self.git_dir.join("HEAD").is_file() {
            self.init()?;
        }
        let mut add = self.cmd();
        add.args(["add", "-A", "--", "."]);
        let mut list = self.cmd();
        list.args(["ls-files", "--others", "--exclude-standard", "-z", "--", "."]);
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
            return git_text(listing);
        }
        let names = std::str::from_utf8(&listing.stdout)
            .map_err(|_| Error::Failed("the work folder contains non-UTF-8 filenames".into()))?;
        let mut big = String::new();
        for path in names.split_terminator('\0') {
            let full = self.workdir.join(path);
            if path.ends_with('/') {
                let exists =
                    run(git(&full).args(["rev-parse", "--verify", "-q", "HEAD"])).is_ok_and(|out| out.status.success());
                if !exists {
                    add.arg(format!(":(exclude,literal){}", path.trim_end_matches('/')));
                }
            } else if full.symlink_metadata().is_ok_and(|meta| meta.len() > LARGE) {
                big += &format!("/{}\n", literal(path)?);
            }
        }
        if !big.is_empty() {
            let path = self.git_dir.join("info/exclude");
            OpenOptions::new().append(true).create(true).open(path)?.write_all(big.as_bytes())?;
        }
        git_text(run(&mut add)?)?;
        self.git(&["commit", "-q", "--allow-empty", "--no-verify", "-m", &message.replace('\0', "")])?;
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
        let label = label.chars().take(200).collect::<String>();
        let result = (|| -> Result<String> {
            let _lock = self.lock()?;
            let id = self.commit(&format!("before: {label}"))?;
            let mut list = self.entries();
            let owner = name(self.index.parent().unwrap_or(Path::new("")));
            list.push(json!({"commit":id,"label":label,"time":util::float(util::now()),"owner":owner}));
            self.save(list)?;
            Ok(id)
        })();
        let mut state = self.state.lock().unwrap();
        match result {
            Ok(id) => {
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

    fn finish_locked(&self, commit: &str) -> Result<String> {
        let mut list = self.entries();
        let entry = list
            .iter_mut()
            .find(|v| v["commit"] == commit)
            .ok_or_else(|| Error::Failed("unknown checkpoint".into()))?;
        if let Some(id) = entry["end"].as_str() {
            return Ok(id.into());
        }
        let id = self.commit("now")?;
        entry["end"] = json!(id);
        entry["end_time"] = util::float(util::now());
        self.save(list)?;
        Ok(id)
    }

    pub fn finish(&self, commit: &str) -> Result<String> {
        let _lock = self.lock()?;
        self.finish_locked(commit)
    }

    /// Finish a checkpoint and compute its diff under a single snapshot lock.
    pub(crate) fn finish_and_diff(&self, commit: &str, max_chars: usize, paths: &[String]) -> Result<(String, Value)> {
        let _lock = self.lock()?;
        let end = self.finish_locked(commit)?;
        let diff = self.diff_locked(commit, &end, max_chars, paths)?;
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
        let _lock = self.lock()?;
        self.pairs(id, &self.commit("now")?, &[])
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
        let status: BTreeMap<_, _> = self.pairs(id, to, paths)?.into_iter().map(|(s, p)| (p, s)).collect();
        if status.is_empty() {
            return Ok(json!({"commit":id,"to":to,"files":[],"patch":"","cut":false}));
        }
        let get = |args: &[&str]| {
            let mut cmd = self.cmd();
            cmd.args(["diff", "--no-renames", "--no-ext-diff", "--no-textconv"]).args(args).args([id, to, "--"]);
            cmd.args(paths.iter().map(|p| format!(":(literal){p}")));
            git_text(run(&mut cmd)?)
        };
        let mut files = vec![];
        for row in get(&["--numstat", "-z"])?.split_terminator('\0') {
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
            let mut text = get(&["--no-color", "--unified=3"])?;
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
