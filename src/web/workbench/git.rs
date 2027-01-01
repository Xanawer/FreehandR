//! Git commands for the workbench. Input is passed as individual arguments. Paths are literal and
//! resolved relative to the repository even when the conversation was started in a subdirectory.
pub(super) mod flow;
use super::*;
use crate::{mcp, process};
pub(in crate::web) use flow::{new_worktree, summary, PullRequests};
use std::process::Command;
use std::sync::LazyLock;
use std::time::Duration;

static SSH_REMOTE_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9_.-]+@[A-Za-z0-9_.-]+:[A-Za-z0-9_./-]+$").unwrap());

fn run(root: &Path, program: &str, args: &[&str], timeout: u64) -> Result<String> {
    let mut cmd = Command::new(program);
    cmd.current_dir(root);
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("GIT_LITERAL_PATHSPECS", "1").env("GIT_TERMINAL_PROMPT", "0");
    if program == "git" {
        cmd.args(["-c", "core.fsmonitor=false", "-c", "credential.interactive=false"]);
    }
    let out = process::capture(cmd.args(args), &[], Duration::from_secs(timeout), 4_000_000).map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut {
            problem(409, "The operation timed out. Check the terminal before trying it again.")
        } else {
            problem(409, &format!("Could not start {program}. Is it installed?"))
        }
    })?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(if out.stderr.is_empty() { &out.stdout } else { &out.stderr });
        let why = if err.is_empty() { "The operation failed." } else { err.trim() };
        let msg = why.chars().skip(why.chars().count().saturating_sub(4000)).collect::<String>();
        return Err(problem(409, &msg));
    }
    Ok(util::clip(&String::from_utf8_lossy(&out.stdout), 1_000_000))
}
/// What reading a repository never needs, and what its own config could otherwise make a read start: hooks (a status
/// that refreshes the index runs post-index-change) and a signature check (log.showSignature runs gpg.program). It
/// takes no optional lock and writes no index either.
const READ_ONLY: &[&str] = &["--no-optional-locks", "-c", "core.hooksPath=/dev/null", "-c", "log.showSignature=false"];

/// The content filters Git is configured with here, from any config file.
fn filters(root: &Path) -> Vec<String> {
    let found = query(root, &["config", "-z", "--includes", "--get-regexp", r"^filter\."]);
    let mut names: Vec<String> = found
        .split('\0')
        .filter_map(|entry| entry.lines().next()?.strip_prefix("filter.")?.rsplit_once('.'))
        .map(|(name, _)| name.to_string())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Git that only reads, for what the panels show by themselves: no command the repository's config names is run.
/// Content filters are off, so a file that one of them converts may look changed: see `unchecked`.
fn read_git(root: &Path, names: &[String], args: &[&str]) -> Result<String> {
    let mut own: Vec<String> = READ_ONLY.iter().map(|s| s.to_string()).collect();
    for name in names {
        for var in ["clean=", "smudge=", "process=", "required=false"] {
            own.extend(["-c".to_string(), format!("filter.{name}.{var}")]);
        }
    }
    let args: Vec<&str> = own.iter().map(String::as_str).chain(args.iter().copied()).collect();
    run(root, "git", &args, 20)
}

/// The same for refs and history, where no file contents are converted.
fn look(root: &Path, args: &[&str]) -> Result<String> {
    read_git(root, &[], args)
}

/// Mark the changed files whose filter was turned off: they may not really have changed.
fn unchecked(root: &Path, names: &[String], files: &mut [Value]) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let paths: Vec<String> = files.iter().map(|f| s(f, "path").to_string()).collect();
    let mut filtered = std::collections::HashSet::new();
    // In groups that fit a command line.
    for group in paths.chunks(200) {
        let mut args = vec!["check-attr", "-z", "filter", "--"];
        args.extend(group.iter().map(String::as_str));
        let out = read_git(root, names, &args)?;
        let fields: Vec<&str> = out.split('\0').collect();
        let hit = |f: &&[&str]| f.len() == 3 && names.iter().any(|n| n == f[2]);
        filtered.extend(fields.chunks(3).filter(hit).map(|f| f[0].to_string()));
    }
    for f in files {
        f["unchecked"] = json!(filtered.contains(s(f, "path")) && !matches!(s(f, "worktree"), "?" | "D"));
    }
    Ok(())
}

/// A branch started from origin/main tracks main. Push it under its own name unless Git was explicitly
/// configured to push to the upstream branch. Take the target and tracking decision from the same reading.
fn push_target(root: &Path, branch: &str) -> Option<(String, String, bool)> {
    if branch.is_empty() || branch.starts_with('-') {
        return None;
    }
    let config = |key: &str| look(root, &["config", "--get", key]).unwrap_or_default().trim().to_string();
    let upstream = config(&format!("branch.{branch}.remote"));
    if upstream.is_empty() || upstream == "." {
        return None;
    }
    let first = [config(&format!("branch.{branch}.pushRemote")), config("remote.pushDefault")];
    let remote = first.into_iter().find(|r| !r.is_empty()).unwrap_or_else(|| upstream.clone());
    let merge = config(&format!("branch.{branch}.merge"));
    let tracked = merge.strip_prefix("refs/heads/").filter(|_| remote == upstream);
    let push_upstream = matches!(config("push.default").to_ascii_lowercase().as_str(), "upstream" | "tracking");
    let into = tracked.filter(|_| push_upstream).unwrap_or(branch);
    let track = remote == upstream && into == branch && tracked != Some(branch);
    Some((remote, into.to_string(), track))
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    run(root, "git", args, 20)
}
fn long(root: &Path, args: &[&str]) -> Result<String> {
    run(root, "git", args, 120)
}
fn query(root: &Path, args: &[&str]) -> String {
    git(root, args).unwrap_or_default().trim().to_owned()
}

fn root(cwd: &Path) -> Result<PathBuf> {
    if let Some(found) = session::fast_git_root_no_env(cwd) {
        return match found {
            Some(path) if cwd.starts_with(&path) => Ok(path),
            _ => Err(problem(409, "This folder is not a Git repository.")),
        };
    }
    let dir = git(cwd, &["rev-parse", "--show-toplevel"])?;
    let path = Path::new(dir.trim_end_matches('\n')).canonicalize()?;
    if !cwd.starts_with(&path) {
        return Err(problem(409, "This folder is not a Git repository."));
    }
    Ok(path)
}

fn relative(root: &Path, raw: &str) -> Result<String> {
    if raw.chars().any(|c| c < ' ') {
        return Err(problem(400, "Invalid path."));
    }
    let outside = || problem(403, "That path is outside this working folder.");
    let path = root.join(raw);
    let rel = path.strip_prefix(root).map_err(|_| outside())?;
    let mut clean = PathBuf::new();
    let mut parts = rel.components().peekable();
    while let Some(part) = parts.next() {
        match part {
            std::path::Component::Normal(v) if !v.eq_ignore_ascii_case(".git") => clean.push(v),
            std::path::Component::CurDir => {}
            _ => return Err(outside()),
        }
        let component = root.join(&clean);
        // Git tracks the link at the path itself. Its target may be missing or outside the repository.
        if parts.peek().is_some()
            && component.is_symlink()
            && !component.canonicalize().is_ok_and(|p| p.starts_with(root))
        {
            return Err(outside());
        }
    }
    Ok(if clean.as_os_str().is_empty() { ".".into() } else { clean.to_string_lossy().into_owned() })
}

struct StatusV2 {
    files: Vec<Value>,
    branch: String,
    upstream: String,
    ahead: u64,
    behind: u64,
    initial: bool,
}

fn porcelain_code(ch: u8) -> &'static str {
    match ch {
        b'.' => " ",
        b'M' => "M",
        b'T' => "T",
        b'A' => "A",
        b'D' => "D",
        b'R' => "R",
        b'C' => "C",
        b'U' => "U",
        _ => "?",
    }
}

fn status_v2(root: &Path) -> Result<StatusV2> {
    // Submodules are compared by the commit they are at, not by a status in each: their own config is not read.
    let args = ["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=normal", "--ignore-submodules=dirty"];
    let names = filters(root);
    let text = read_git(root, &names, &args)?;
    let mut fields = text.split_terminator('\0');
    let mut out = StatusV2 {
        files: Vec::new(),
        branch: String::new(),
        upstream: String::new(),
        ahead: 0,
        behind: 0,
        initial: false,
    };
    while let Some(row) = fields.next() {
        if let Some(rest) = row.strip_prefix("# ") {
            if rest == "branch.oid (initial)" {
                out.initial = true;
            } else if let Some(head) = rest.strip_prefix("branch.head ") {
                if head != "(detached)" {
                    out.branch = head.to_owned();
                }
            } else if let Some(up) = rest.strip_prefix("branch.upstream ") {
                out.upstream = up.to_owned();
            } else if let Some(ab) = rest.strip_prefix("branch.ab ") {
                let mut parts = ab.split_whitespace();
                out.ahead = parts.next().and_then(|s| s.strip_prefix('+')).and_then(|s| s.parse().ok()).unwrap_or(0);
                out.behind = parts.next().and_then(|s| s.strip_prefix('-')).and_then(|s| s.parse().ok()).unwrap_or(0);
            }
        } else if let Some(path) = row.strip_prefix("? ") {
            out.files.push(json!({"index":"?","worktree":"?","path":path,"from":Value::Null}));
        } else if row.starts_with("1 ") {
            let mut parts = row.splitn(9, ' ');
            let _ = parts.next();
            let xy = parts.next().unwrap_or("..").as_bytes();
            let Some(path) = parts.nth(6) else { continue };
            let x = porcelain_code(*xy.first().unwrap_or(&b'.'));
            let y = porcelain_code(*xy.get(1).unwrap_or(&b'.'));
            out.files.push(json!({"index":x,"worktree":y,"path":path,"from":Value::Null}));
        } else if row.starts_with("2 ") {
            let mut parts = row.splitn(10, ' ');
            let _ = parts.next();
            let xy = parts.next().unwrap_or("..").as_bytes();
            let Some(path) = parts.nth(7) else { continue };
            let old = fields.next();
            let x = porcelain_code(*xy.first().unwrap_or(&b'.'));
            let y = porcelain_code(*xy.get(1).unwrap_or(&b'.'));
            out.files.push(json!({"index":x,"worktree":y,"path":path,"from":old}));
        } else if row.starts_with("u ") {
            let mut parts = row.splitn(11, ' ');
            let _ = parts.next();
            let xy = parts.next().unwrap_or("..").as_bytes();
            let Some(path) = parts.nth(8) else { continue };
            let x = porcelain_code(*xy.first().unwrap_or(&b'.'));
            let y = porcelain_code(*xy.get(1).unwrap_or(&b'.'));
            out.files.push(json!({"index":x,"worktree":y,"path":path,"from":Value::Null}));
        }
    }
    unchecked(root, &names, &mut out.files)?;
    Ok(out)
}

fn worktrees(root: &Path) -> Result<Vec<Value>> {
    let listing = look(root, &["worktree", "list", "--porcelain", "-z"])?;
    let mut trees = vec![];
    for block in listing.split("\0\0") {
        let mut row = Obj::new();
        for field in block.split_terminator('\0') {
            let (key, text) = field.split_once(' ').unwrap_or((field, ""));
            row.insert(key.into(), json!(text));
        }
        if row.contains_key("worktree") {
            trees.push(Value::Object(row));
        }
    }
    Ok(trees)
}

fn status(root: &Path) -> Result<Value> {
    let (st, branches, remotes, stashes, trees) = std::thread::scope(|sc| {
        let st_h = sc.spawn(|| status_v2(root));
        let br_h = sc.spawn(|| look(root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"]));
        let rem_h = sc.spawn(|| look(root, &["remote"]));
        let stash_h = sc.spawn(|| look(root, &["stash", "list"]));
        let trees = worktrees(root);
        (st_h.join().unwrap(), br_h.join().unwrap(), rem_h.join().unwrap(), stash_h.join().unwrap(), trees)
    });
    let st = st?;
    let branches = branches?;
    let log = if branches.is_empty() {
        String::new()
    } else {
        look(root, &["log", "-30", "--format=%h%x09%an%x09%ar%x09%s"])?
    };
    let remotes = remotes?;
    let stashes = stashes?;
    Ok(json!({"root":root,"branch":st.branch,
        "branches":branches.lines().collect::<Vec<_>>(),"log":log,"files":st.files,
        "upstream":st.upstream,"ahead":st.ahead,"behind":st.behind,"worktrees":trees?,
        "remotes":remotes.lines().collect::<Vec<_>>(),"stashes":stashes.lines().collect::<Vec<_>>()}))
}

pub(super) fn read(cwd: &Path, action: &str, d: &Value) -> Result<Value> {
    // A folder outside any repository is an ordinary place to talk, not something broken to try again.
    if action == "git" && crate::util::which("git").is_some() && session::git_root(cwd).is_none() {
        return Ok(json!({"repo":false}));
    }
    let root = &root(cwd)?;
    let mut result = json!({});
    let patch = match action {
        "git" => return status(root),
        "git-commit" => {
            let rev = s(d, "commit");
            if !(4..=64).contains(&rev.len()) || !rev.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(problem(400, "Invalid commit ID."));
            }
            read_git(
                root,
                &filters(root),
                &["-c", "core.quotePath=false", "show", "--no-ext-diff", "--no-textconv", "--no-color", rev, "--"],
            )?
        }
        _ => {
            let path = relative(root, s(d, "path"))?;
            result["path"] = json!(path);
            if d["untracked"] == "1" && root.join(&path).is_symlink() {
                format!("+{}", root.join(&path).read_link()?.to_string_lossy())
            } else if d["untracked"] == "1" {
                let file = folders::inside(root, &path)?;
                let bytes = crate::web::files::read(&file, 1_000_000, "This file is too large to show as a diff.")
                    .map_err(|_| problem(400, "This file is too large to show as a diff."))?;
                match std::str::from_utf8(&bytes) {
                    Ok(text) => util::splitlines(text).map(|line| format!("+{line}")).collect::<Vec<_>>().join("\n"),
                    Err(_) => "Binary file. Open the file preview instead.".into(),
                }
            } else {
                let mut args = vec![
                    "-c",
                    "core.quotePath=false",
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--ignore-submodules=dirty",
                ];
                if d["staged"] == "1" {
                    args.push("--cached");
                }
                args.extend(["--", path.as_str()]);
                read_git(root, &filters(root), &args)?
            }
        }
    };
    result["cut"] = json!(patch.chars().count() > 400_000);
    result["patch"] = json!(util::clip(&patch, 400_000));
    Ok(result)
}

fn confirm(d: &Value, msg: &str) -> Result<()> {
    if d["confirm"] == true {
        Ok(())
    } else {
        Err(problem(400, msg))
    }
}

fn branch_name(root: &Path, raw: &str) -> Result<String> {
    let branch = raw.trim();
    if branch.is_empty() {
        return Err(problem(400, "Name the branch."));
    }
    if branch.starts_with('-')
        || branch.chars().count() > 200
        || query(root, &["check-ref-format", "--branch", branch]) != branch
    {
        return Err(problem(400, "Invalid branch name."));
    }
    Ok(branch.into())
}

fn commit(root: &Path, d: &Value, all: bool) -> Result<String> {
    let message = s(d, "message");
    if message.trim().is_empty() {
        return Err(problem(400, "Write a commit message."));
    }
    if all {
        git(root, &["add", "--all"])?;
    }
    long(root, &["commit", "-m", &util::clip(message, 10_000)])
}

fn file_action(root: &Path, op: &str, d: &Value) -> Result<String> {
    let invalid = || problem(400, "Invalid paths.");
    let paths = d["paths"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|p| relative(root, p.as_str().ok_or_else(invalid)?))
        .collect::<Result<Vec<_>>>()?;
    if paths.is_empty() {
        return Err(problem(400, "Select at least one file."));
    }
    let mut args = match op {
        "stage" => vec!["add", "--"],
        "unstage" if git(root, &["rev-parse", "--verify", "HEAD"]).is_ok() => vec!["restore", "--staged", "--"],
        "unstage" => vec!["rm", "--cached", "--"],
        _ => {
            confirm(d, "Confirm discarding these unstaged changes.")?;
            vec!["restore", "--worktree", "--"]
        }
    };
    args.extend(paths.iter().map(String::as_str));
    git(root, &args)
}

fn remote(root: &Path, d: &Value, add: bool) -> Result<String> {
    let name = s(d, "name");
    if !mcp::valid_name(name) {
        return Err(problem(400, "Choose a valid remote name."));
    }
    confirm(d, "Confirm the remote configuration change.")?;
    if !add {
        return git(root, &["remote", "remove", name]);
    }
    let url = s(d, "url");
    if url.starts_with("https://") {
        endpoint(url)?;
    } else if !SSH_REMOTE_RE.is_match(url) {
        return Err(problem(400, "Use an HTTPS or user@host:repository Git URL."));
    }
    git(root, &["remote", "add", name, url])
}

impl Hub {
    pub(super) fn git_action(&self, cwd: &Path, d: &Value) -> Result<Value> {
        self.idle_folder(cwd)?;
        let root = &root(cwd)?;
        let op = s(d, "action");
        let out = match op {
            "stage" | "unstage" | "discard" => file_action(root, op, d)?,
            "commit" => commit(root, d, false)?,
            "commit-all" | "commit-push" | "push-auto" | "create-pr" | "merge-back" => {
                return self.git_flow(root, op, d);
            }
            "branch-delete" => {
                let branch = branch_name(root, s(d, "branch"))?;
                confirm(d, "Confirm deleting the merged branch.")?;
                git(root, &["branch", "--delete", "--", &branch])?
            }
            "remote-add" | "remote-remove" => remote(root, d, op == "remote-add")?,
            "fetch" | "pull" | "push" => {
                confirm(d, "Confirm the remote operation.")?;
                if op == "push" {
                    let upstream = Some(s(d, "upstream")).filter(|u| !u.is_empty());
                    flow::push(root, upstream, d["expect"].as_str())?
                } else if op == "pull" {
                    long(root, &["pull", "--ff-only"])?
                } else {
                    long(root, &[op])?
                }
            }
            "switch" | "branch" | "merge" | "worktree-add" => {
                let branch = branch_name(root, s(d, "branch"))?;
                match op {
                    "switch" => long(root, &["switch", &branch])?,
                    "branch" => long(root, &["switch", "-c", &branch])?,
                    "merge" => long(root, &["merge", "--no-edit", &branch])?,
                    _ => {
                        let (path, out) = new_worktree(root, &branch, "", false)?;
                        projects::list_project(&path, true).map_err(Error::refused)?;
                        return Ok(json!({"output":out,"path":path}));
                    }
                }
            }
            "worktree-remove" => {
                let raw = s(d, "path");
                let path = Path::new(raw).canonicalize().map_err(|_| problem(400, "Unknown worktree."))?;
                if !worktrees(root)?
                    .iter()
                    .any(|w| Path::new(s(w, "worktree")).canonicalize().ok().as_ref() == Some(&path))
                {
                    return Err(problem(400, "Unknown worktree."));
                }
                if &path == root {
                    return Err(problem(400, "Cannot remove the current worktree."));
                }
                confirm(d, "Confirm removing the clean worktree.")?;
                self.idle_folder(&path)?;
                self.terminals.movable(&path)?;
                if folders::records(false).iter().any(|i| i.cwd().is_some_and(|p| Path::new(&p) == path)) {
                    return Err(problem(409, "Move active conversations to Trash before removing their worktree."));
                }
                git(root, &["worktree", "remove", "--", &path.to_string_lossy()])?
            }
            "stash" => git(root, &["stash", "push", "-u"])?,
            "stash-pop" => git(root, &["stash", "pop"])?,
            _ => return Err(problem(400, "Unknown Git operation.")),
        };
        Ok(json!({"output":out}))
    }
}
