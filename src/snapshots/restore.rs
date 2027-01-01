//! Reverse only the changes between each turn's recorded start and end. The preview is also the restore plan.
//! A later edit is merged, or an explicit conflict. The folder is checked again after a confirmation.
use super::{check_id, entries, git, name, run, safe_path, spans, Changes, Error, Result, Snapshots};
use crate::util;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Eq, PartialEq, Debug)]
enum Version {
    File(bool, Vec<u8>),
    Link(Vec<u8>),
}
type Content = Option<Version>;
type Tree = BTreeMap<String, (String, String)>;

#[derive(Debug)]
struct Step {
    path: String,
    current: Content,
    result: Content,
    kept: bool,
    conflict: bool,
}

impl Step {
    fn status(&self) -> &'static str {
        if self.current.is_none() {
            "D"
        } else if self.result.is_none() {
            "A"
        } else {
            "M"
        }
    }
}

#[derive(Debug)]
pub struct Restore {
    now: String,
    index: PathBuf,
    entries: Vec<Value>,
    truncate: Option<usize>,
    steps: Vec<Step>,
}

impl Restore {
    pub fn changes(&self) -> Changes {
        self.steps.iter().map(|s| (s.status().into(), s.path.clone())).collect()
    }

    pub fn conflicts(&self) -> Vec<String> {
        self.steps.iter().filter(|s| s.conflict).map(|s| s.path.clone()).collect()
    }

    /// The review refers to the exact contents the person saw in the diff.
    pub(crate) fn matches_diff(&self, snaps: &Snapshots, shown: &str) -> Result<bool> {
        let paths: Vec<_> = self.steps.iter().map(|step| step.path.clone()).collect();
        Ok(paths.is_empty() || snaps.pairs(shown, &self.now, &paths)?.is_empty())
    }

    pub fn files(&self) -> Result<Vec<Value>> {
        self.steps
            .iter()
            .map(|step| {
                let (binary, added, deleted) = counts(&step.current, &step.result)?;
                Ok(json!({"path":step.path,"status":step.status(),"kept":step.kept,"conflict":step.conflict,
                "binary":binary,"added":added,"deleted":deleted}))
            })
            .collect()
    }
}

fn nested(path: &str) -> Error {
    Error::Failed(format!(
        "Cannot restore files: nested Git repository at {path}. \
        The checkpoint does not contain its files or history. No files were changed; checkpoints were kept."
    ))
}

fn in_the_way(path: &str) -> Error {
    Error::Failed(format!(
        "{path} is in the way of a file the agent removed, and holds files that could not be put back afterwards. \
         Nothing was restored. Move it somewhere else, then try again."
    ))
}

fn merge(now: &Content, after: &Content, before: &Content) -> Result<Option<Version>> {
    let (Some(Version::File(ours, a)), Some(Version::File(end, b)), Some(Version::File(start, c))) =
        (now, after, before)
    else {
        return Ok(None);
    };
    if a.contains(&0) || b.contains(&0) || c.contains(&0) {
        return Ok(None);
    }
    let dir = tempfile::tempdir()?;
    for (path, bytes) in [("current", a), ("end", b), ("start", c)] {
        fs::write(dir.path().join(path), bytes)?;
    }
    let res = run(git(dir.path()).args(["merge-file", "-p", "current", "end", "start"]))?;
    let mode = if ours == end { *start } else { *ours };
    Ok(res.status.success().then_some(Version::File(mode, res.stdout)))
}

fn bytes(v: &Content) -> &[u8] {
    match v {
        Some(Version::File(_, x) | Version::Link(x)) => x,
        None => &[],
    }
}

/// Myers shortest edit script distance over line slices, bounded to `max_d`.
/// Returns `Some((added, deleted))` matching `git diff --numstat`, or `None` if edit distance > `max_d`.
fn myers_line_counts(a: &[&[u8]], b: &[&[u8]], max_d: usize) -> Option<(usize, usize)> {
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut a_end = a.len();
    let mut b_end = b.len();
    while a_end > pre && b_end > pre && a[a_end - 1] == b[b_end - 1] {
        a_end -= 1;
        b_end -= 1;
    }
    let a = &a[pre..a_end];
    let b = &b[pre..b_end];
    let (n, m) = (a.len(), b.len());
    if n == 0 || m == 0 {
        return Some((m, n));
    }
    let limit = (n + m).min(max_d);
    let offset = limit as isize;
    let mut v = vec![0isize; 2 * limit + 1];
    for d in 0..=limit {
        let d_i = d as isize;
        let mut k = -d_i;
        while k <= d_i {
            let idx = (k + offset) as usize;
            let mut x = if k == -d_i || (k != d_i && v[idx - 1] < v[idx + 1]) { v[idx + 1] } else { v[idx - 1] + 1 };
            let mut y = x - k;
            while (x as usize) < n && (y as usize) < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if x as usize >= n && y as usize >= m {
                let added = (d + m - n) / 2;
                let deleted = (d + n - m) / 2;
                return Some((added, deleted));
            }
            k += 2;
        }
    }
    None
}

fn counts(old: &Content, new: &Content) -> Result<(bool, usize, usize)> {
    let (a, b) = (bytes(old), bytes(new));
    if a.contains(&0) || b.contains(&0) {
        return Ok((true, 0, 0));
    }
    if a == b {
        return Ok((false, 0, 0));
    }
    let a_lines: Vec<&[u8]> = a.split_inclusive(|&c| c == b'\n').collect();
    let b_lines: Vec<&[u8]> = b.split_inclusive(|&c| c == b'\n').collect();
    if let Some((added, deleted)) = myers_line_counts(&a_lines, &b_lines, 4096) {
        return Ok((false, added, deleted));
    }
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("a"), a)?;
    fs::write(dir.path().join("b"), b)?;
    let res = run(git(dir.path()).args(["diff", "--no-index", "--numstat", "--no-ext-diff", "a", "b"]))?;
    let text = String::from_utf8_lossy(&res.stdout);
    let mut cols = text.split('\t');
    let mut num = || cols.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    Ok((false, num(), num()))
}

fn id<'a>(entry: &'a Value, key: &str) -> Result<&'a str> {
    let value = entry[key].as_str().unwrap_or("");
    check_id(value)?;
    Ok(value)
}

impl Snapshots {
    pub(crate) fn overwritten(&self) -> Option<(String, Vec<String>)> {
        self.state.lock().unwrap().overwritten.clone()
    }

    pub fn take_overwritten(&self) -> Option<(String, Vec<String>)> {
        self.state.lock().unwrap().overwritten.take()
    }

    fn check_overlap(&self, selected: &[Value]) -> Result<()> {
        let first = selected[0]["time"].as_f64().unwrap_or_default();
        let last = selected.last().unwrap()["end_time"].as_f64().unwrap_or(f64::INFINITY);
        let selected_commits: std::collections::HashSet<&str> =
            selected.iter().filter_map(|e| e["commit"].as_str()).collect();
        let Some(root) = self.index.parent().and_then(Path::parent) else { return Ok(()) };
        for dir in root.read_dir()?.flatten().map(|d| d.path()) {
            let index = dir.join("snapshots.json");
            if index == self.index || !index.metadata().is_ok_and(|m| m.is_file() && m.len() > 2) {
                continue;
            }
            let Ok(cfg) = util::read_json(&dir.join("config.json")) else { continue };
            let Some(work) = cfg["workdir"].as_str() else { continue };
            let work_path = Path::new(work);
            if work_path != self.workdir && !work_path.canonicalize().is_ok_and(|p| p == self.workdir) {
                continue;
            }
            for entry in entries(&index) {
                if entry["owner"] != name(&dir)
                    || entry["commit"].as_str().is_some_and(|c| selected_commits.contains(c))
                {
                    continue;
                }
                if entry["time"].as_f64().unwrap_or_default() < last
                    && entry["end_time"].as_f64().unwrap_or(f64::INFINITY) > first
                {
                    return Err(Error::Failed(
                        "Another session overlapped this turn in the same folder. \
                        Authorship is ambiguous; review the diff and restore individual changes in Git, \
                        or use separate worktrees for parallel work."
                            .into(),
                    ));
                }
            }
        }
        Ok(())
    }

    fn tree(&self, commit: &str, paths: &[String]) -> Result<Tree> {
        check_id(commit)?;
        let mut tree = BTreeMap::new();
        for batch in paths.chunks(150) {
            let wanted: std::collections::HashSet<&str> = batch.iter().map(String::as_str).collect();
            let mut cmd = self.cmd();
            cmd.args(["--literal-pathspecs", "ls-tree", "-r", "-z", "--full-tree", commit, "--"]).args(batch);
            for row in super::git_text(run(&mut cmd)?)?.split_terminator('\0') {
                let Some((meta, path)) = row.split_once('\t') else { continue };
                if !wanted.contains(path) {
                    continue;
                }
                let mut cols = meta.split_whitespace();
                let mode = cols.next().unwrap_or("");
                let oid = cols.nth(1).unwrap_or("");
                if mode == "160000" {
                    return Err(nested(path));
                }
                check_id(oid)?;
                tree.insert(path.into(), (mode.into(), oid.into()));
            }
        }
        Ok(tree)
    }

    /// Prefetch all unique blob OIDs across `trees` with `git cat-file --batch` instead of spawning one
    /// `git cat-file blob` process per file per turn.
    fn load_blobs<'a>(&self, trees: impl IntoIterator<Item = &'a Tree>) -> std::collections::HashMap<String, Vec<u8>> {
        let mut unique = BTreeSet::new();
        for tree in trees {
            for (_, oid) in tree.values() {
                unique.insert(oid.as_str());
            }
        }
        let oids: Vec<&str> = unique.into_iter().collect();
        let mut blobs = std::collections::HashMap::with_capacity(oids.len());
        for chunk in oids.chunks(64) {
            let mut input = Vec::with_capacity(chunk.len() * 42);
            for oid in chunk {
                input.extend_from_slice(oid.as_bytes());
                input.push(b'\n');
            }
            let Ok(out) = super::run_with_input(self.cmd().args(["cat-file", "--batch"]), &input) else {
                continue;
            };
            if !out.status.success() {
                continue;
            }
            let data = out.stdout;
            let mut pos = 0usize;
            while pos < data.len() {
                let Some(nl) = data[pos..].iter().position(|&b| b == b'\n') else { break };
                let Ok(header) = std::str::from_utf8(&data[pos..pos + nl]) else { break };
                pos += nl + 1;
                let mut parts = header.split_whitespace();
                let Some(oid) = parts.next() else { break };
                let Some(kind) = parts.next() else { break };
                if kind == "missing" {
                    continue;
                }
                let Some(size) = parts.next().and_then(|s| s.parse::<usize>().ok()) else { break };
                if pos + size > data.len() {
                    break;
                }
                if kind == "blob" {
                    blobs.insert(oid.to_owned(), data[pos..pos + size].to_vec());
                }
                pos += size;
                if data.get(pos) == Some(&b'\n') {
                    pos += 1;
                }
            }
        }
        blobs
    }

    fn version_with(
        &self,
        tree: &Tree,
        path: &str,
        blobs: &std::collections::HashMap<String, Vec<u8>>,
    ) -> Result<Content> {
        let Some((mode, oid)) = tree.get(path) else {
            return Ok(None);
        };
        let bytes = match blobs.get(oid) {
            Some(b) => b.clone(),
            None => {
                let res = run(self.cmd().args(["cat-file", "blob", oid]))?;
                if !res.status.success() {
                    return Err(Error::Failed(format!(
                        "Cannot restore {path}: the saved content is unavailable. No files were changed. \
                        The checkpoints were kept."
                    )));
                }
                res.stdout
            }
        };
        match mode.as_str() {
            "100644" | "100755" => Ok(Some(Version::File(mode == "100755", bytes))),
            "120000" => Ok(Some(Version::Link(bytes))),
            _ => Err(nested(path)),
        }
    }

    /// Missing end records are accepted for old-format snapshots only when the caller explicitly requests it.
    pub fn preview_restore_to(&self, commit: &str, require_end: bool) -> Result<Restore> {
        check_id(commit)?;
        super::settle(&self.index);
        let _guard = self.lock()?;
        let list = self.entries();
        let at = list.iter().position(|v| v["commit"] == commit).ok_or_else(|| {
            let gone = "That file checkpoint is no longer in this session; only the conversation can go back.";
            Error::Failed(gone.into())
        })?;
        let rows = &list[at..];
        if rows.iter().any(|e| e["end"].as_str().is_none()) {
            if require_end || rows.iter().any(|e| e["end"].is_null() && !e["owner"].is_null()) {
                return Err(Error::Failed(
                    "These checkpoints have no recorded turn end. \
                    Use Git to restore reviewed files."
                        .into(),
                ));
            }
            return self.direct_plan(commit, None, list, Some(at));
        }
        let mut paths = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut turns = vec![];
        for entry in rows {
            turns.extend(spans(entry)?);
        }
        for &(before, after) in &turns {
            ids.extend([before, after]);
            if before != after {
                paths.extend(self.pairs(before, after, &[])?.into_iter().map(|(_, p)| p));
            }
        }
        let paths: Vec<_> = paths.into_iter().collect();
        if paths.is_empty() {
            // These turns changed nothing, so there is no need to look at the folder.
            let now = id(rows.last().unwrap(), "end")?.to_string();
            return Ok(Restore { now, index: self.index.clone(), entries: list, truncate: Some(at), steps: vec![] });
        }
        self.check_overlap(rows)?;
        let (now, _) = self.commit_some("before safe restore", false, Some(&paths), self.limits.turn)?;
        ids.insert(now.as_str());
        let trees = ids.into_iter().map(|id| Ok((id, self.tree(id, &paths)?))).collect::<Result<BTreeMap<_, _>>>()?;
        let blobs = self.load_blobs(trees.values());
        let left_out = trees.keys().map(|id| Ok((*id, self.left_out(id)?))).collect::<Result<BTreeMap<_, _>>>()?;
        let mut steps = vec![];
        for path in paths {
            // A file that grew past the limit was not deleted, whatever its checkpoints hold.
            let outgrown = |id: &str| !trees[id].contains_key(&path) && left_out[id].has(&path);
            if outgrown(&now) || turns.iter().any(|(from, to)| trees[from].contains_key(&path) && outgrown(to)) {
                continue;
            }
            let current = self.version_with(&trees[now.as_str()], &path, &blobs)?;
            let mut result = current.clone();
            let (mut kept, mut conflict) = (false, false);
            for (before, after) in turns.iter().rev() {
                let (t0, t1) = (&trees[before], &trees[after]);
                // Ignored when the turn began, so not a file the turn added.
                let ignored = !t0.contains_key(&path) && left_out[before].has(&path);
                if t0.get(&path) == t1.get(&path) || ignored {
                    continue;
                }
                let before = self.version_with(t0, &path, &blobs)?;
                let after = self.version_with(t1, &path, &blobs)?;
                if result == after {
                    result = before;
                } else if result == before {
                    continue;
                } else if let Some(new) = merge(&result, &after, &before)? {
                    result = Some(new);
                    kept = true;
                } else {
                    result = self.version_with(&trees[commit], &path, &blobs)?;
                    conflict = true;
                    kept = false;
                    break;
                }
            }
            if current != result {
                steps.push(Step { path, current, result, kept, conflict });
            }
        }
        self.preflight(&steps)?;
        Ok(Restore { now, index: self.index.clone(), entries: list, truncate: Some(at), steps })
    }

    fn direct_plan(
        &self,
        commit: &str,
        paths: Option<&[String]>,
        list: Vec<Value>,
        truncate: Option<usize>,
    ) -> Result<Restore> {
        // Selected files must not depend on whether the rest of the folder fits into a snapshot.
        let (now, _) = self.commit_some("now", false, paths, self.limits.turn)?;
        let only: Option<std::collections::HashSet<&str>> = paths.map(|f| f.iter().map(String::as_str).collect());
        let paths = self
            .covered(commit, &now, paths.unwrap_or_default())?
            .into_iter()
            .map(|(_, p)| p)
            .filter(|p| only.as_ref().is_none_or(|set| set.contains(p.as_str())))
            .collect::<Vec<_>>();
        let before = self.tree(commit, &paths)?;
        let current = self.tree(&now, &paths)?;
        let blobs = self.load_blobs([&before, &current]);
        let mut steps = vec![];
        for path in paths {
            let result = self.version_with(&before, &path, &blobs)?;
            let current = self.version_with(&current, &path, &blobs)?;
            steps.push(Step { path, current, result, kept: false, conflict: false });
        }
        self.preflight(&steps)?;
        Ok(Restore { now, index: self.index.clone(), entries: list, truncate, steps })
    }

    /// Keep the files from before an overwrite, for as long as they can be asked for. Nothing is overwritten before
    /// that.
    fn keep(&self, commit: &str) -> Result<()> {
        self.git(&["update-ref", &format!("{}{commit}", super::maintain::RECOVERY), commit]).map(|_| ())
    }

    pub fn preview_paths(&self, commit: &str, paths: &[String]) -> Result<Restore> {
        let _lock = self.lock()?;
        self.direct_plan(commit, Some(paths), self.entries(), None)
    }

    pub fn restore_paths(&self, commit: &str, paths: &[String]) -> Result<Changes> {
        self.restore_checked(commit, paths, None).map(|(_, changes)| changes)
    }

    /// Put back only `paths`, when they are still as in `expected`. Also returns the commit of the files before, so
    /// recovery can use exactly the version that was checked.
    pub fn restore_checked(&self, commit: &str, paths: &[String], expected: Option<&str>) -> Result<(String, Changes)> {
        let plan = self.preview_paths(commit, paths)?;
        if let Some(shown) = expected {
            if self.tree(shown, paths)? != self.tree(&plan.now, paths)? {
                return Err(Error::Failed(
                    "The selected files changed. Review the latest changes and try again.".into(),
                ));
            }
        }
        let before = plan.now.clone();
        if !plan.steps.is_empty() {
            self.keep(&before)?;
        }
        Ok((before, self.apply(plan, false)?))
    }

    pub fn restore_to(&self, commit: &str, require_end: bool, force: bool) -> Result<Changes> {
        let plan = self.preview_restore_to(commit, require_end)?;
        if require_end && plan.steps.is_empty() {
            return Ok(vec![]); // nothing went back, so the checkpoint stays
        }
        self.apply(plan, force)
    }

    pub fn undo(&self, require_end: bool, force: bool) -> Result<Option<(Value, Changes)>> {
        let Some(last) = self.last() else { return Ok(None) };
        let plan = self.preview_restore_to(id(&last, "commit")?, require_end)?;
        Ok(Some((last, self.apply(plan, force)?)))
    }

    pub fn apply(&self, plan: Restore, force: bool) -> Result<Changes> {
        let _lock = self.lock()?;
        if plan.index != self.index || plan.entries != self.entries() {
            return Err(Error::Failed("The checkpoint list changed. Review the changes again.".into()));
        }
        let conflicts = plan.conflicts();
        if !conflicts.is_empty() && !force {
            return Err(Error::Conflict(conflicts));
        }
        if let Some(at) = plan.truncate {
            self.check_overlap(&plan.entries[at..])?;
        }
        self.preflight(&plan.steps)?;
        if !conflicts.is_empty() {
            self.keep(&plan.now)?;
        }
        let changes = plan.changes();
        let apply = self.install(&plan.steps, false).and_then(|_| {
            if let Some(at) = plan.truncate {
                self.save(plan.entries[..at].to_vec())?;
            }
            Ok(())
        });
        if let Err(e) = apply {
            if let Err(rollback) = self.install(&plan.steps, true) {
                let _ = self.keep(&plan.now); // named in the message, for whoever repairs this by hand
                return Err(Error::Failed(format!(
                    "{e}. Restore failed; recovery checkpoint {}: {rollback}",
                    plan.now
                )));
            }
            return Err(e);
        }
        let mut state = self.state.lock().unwrap();
        state.overwritten = (!conflicts.is_empty()).then_some((plan.now, conflicts));
        Ok(changes)
    }

    fn preflight(&self, steps: &[Step]) -> Result<()> {
        let removed: BTreeSet<_> = steps.iter().filter(|s| s.result.is_none()).map(|s| s.path.as_str()).collect();
        for step in steps {
            safe_path(&step.path)?;
            let path = self.workdir.join(&step.path);
            if path.starts_with(&self.git_dir) || path.starts_with(&self.home) && !self.workdir.starts_with(&self.home)
            {
                return Err(Error::Failed("Cannot restore Freehand's own data.".into()));
            }
            let changed =
                || Error::Failed(format!("{} changed since the preview. Review the changes again.", step.path));
            let mut dir = self.workdir.clone();
            let mut blocked = false;
            for part in Path::new(&step.path).parent().unwrap().components() {
                dir.push(part);
                if dir.is_symlink() {
                    return Err(Error::Failed(format!("Cannot restore through link {}", dir.display())));
                }
                if dir.join(".git").symlink_metadata().is_ok() {
                    return Err(nested(&step.path));
                }
                if dir.is_file() {
                    let rel = dir.strip_prefix(&self.workdir).unwrap().to_string_lossy();
                    if !removed.contains(rel.as_ref()) {
                        return Err(changed());
                    }
                    blocked = true;
                    break;
                }
            }
            if blocked && step.current.is_none() {
                continue;
            }
            match (path.symlink_metadata(), &step.current) {
                (Err(e), None) if e.kind() == io::ErrorKind::NotFound => {}
                (Ok(m), Some(Version::File(exec, expected))) if m.is_file() => {
                    if m.len() != expected.len() as u64
                        || (m.permissions().mode() & 0o111 != 0) != *exec
                        || fs::read(&path)? != *expected
                    {
                        return Err(changed());
                    }
                }
                (Ok(m), Some(Version::Link(expected))) if m.is_symlink() => {
                    if fs::read_link(&path)?.as_os_str().as_encoded_bytes() != expected {
                        return Err(changed());
                    }
                }
                (Ok(m), _) if m.is_dir() => {
                    // Never recursively remove a directory. Every non-directory must be separately tracked and
                    // selected for removal. This also protects ignored files and nested repositories.
                    let mut pending = vec![path];
                    while let Some(dir) = pending.pop() {
                        if dir.join(".git").symlink_metadata().is_ok() {
                            return Err(nested(&step.path));
                        }
                        for entry in dir.read_dir()? {
                            let entry = entry?;
                            let p = entry.path();
                            if entry.file_type()?.is_dir() {
                                pending.push(p);
                                continue;
                            }
                            let rel = p.strip_prefix(&self.workdir).unwrap().to_string_lossy();
                            if !removed.contains(rel.as_ref()) {
                                return Err(in_the_way(&step.path));
                            }
                        }
                    }
                    if step.current.is_some() {
                        return Err(changed());
                    }
                }
                // Not in the tree of the files now, so nothing could give it back: a file left out of snapshots.
                (Ok(_), None) => return Err(in_the_way(&step.path)),
                _ => return Err(changed()),
            }
        }
        Ok(())
    }

    fn install(&self, steps: &[Step], rollback: bool) -> Result<()> {
        let wanted = |s: &Step| if rollback { s.current.is_some() } else { s.result.is_some() };
        for step in steps.iter().rev().filter(|s| !wanted(s)) {
            let file = self.workdir.join(&step.path);
            if file.is_symlink() || file.is_file() {
                fs::remove_file(&file)?;
            }
            for dir in file.ancestors().skip(1) {
                if dir == self.workdir || dir.is_symlink() || fs::remove_dir(dir).is_err() {
                    break;
                }
            }
        }
        for step in steps.iter().filter(|s| wanted(s)) {
            let file = self.workdir.join(&step.path);
            let parent = file.parent().unwrap();
            fs::create_dir_all(parent)?;
            if parent.canonicalize()? != parent {
                return Err(Error::Failed("Cannot restore through a symbolic link.".into()));
            }
            if file.is_dir() && !file.is_symlink() {
                fs::remove_dir(&file)?;
            }
            let item = if rollback { &step.current } else { &step.result };
            match item {
                Some(Version::File(executable, data)) => {
                    let mode = file
                        .symlink_metadata()
                        .ok()
                        .filter(|m| m.is_file())
                        .map_or(0o644, |m| m.permissions().mode() & 0o666);
                    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
                    temp.write_all(data)?;
                    let mode = if *executable { mode | 0o111 } else { mode };
                    temp.as_file().set_permissions(fs::Permissions::from_mode(mode))?;
                    temp.persist(&file).map_err(|e| e.error)?;
                }
                Some(Version::Link(target)) => {
                    let tmp = tempfile::tempdir_in(parent)?;
                    let link = tmp.path().join("link");
                    symlink(OsString::from_vec(target.clone()), &link)?;
                    fs::rename(link, &file)?;
                }
                None => {}
            }
        }
        Ok(())
    }
}
