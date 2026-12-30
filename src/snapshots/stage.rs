//! Bring a store's index up to the files now, within limits. The store is a bounded undo history, not a second copy
//! of downloads.
//!
//! Git never reads the working files to store them: a file can grow between a size check and `git add`. Each changed
//! file is read once, up to its size, and Git hashes that copy.
use super::{check_id, git, git_text, run, run_with_input, Error, Result, Snapshots, IGNORE};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const DOWNLOADS: &[&str] = &[".part", ".crdownload", ".download"];
const NO_FILE: &str = "0000000000000000000000000000000000000000";
/// Snapshots keep the original bytes: no line-ending change, and no filter that the project names.
const ATTRIBUTES: &str = "* -text -crlf -filter -ident -working-tree-encoding\n";

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// A larger file is left out.
    pub file: u64,
    /// The changed contents that one turn may add, across its start and its end.
    pub turn: u64,
    /// The disk space that stays free.
    pub free: u64,
    /// The checkpoints one session keeps.
    pub checkpoints: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { file: 10 << 20, turn: 100 << 20, free: 512 << 20, checkpoints: 100 }
    }
}

pub(super) struct Staged {
    /// Files, and "name/" for folders, that are there but not saved.
    pub left_out: Vec<String>,
    pub bytes: u64,
}

fn download(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    DOWNLOADS.iter().any(|end| name.ends_with(end))
}

pub(super) fn free_space(path: &Path) -> io::Result<u64> {
    let disk = rustix::fs::statvfs(path)?;
    Ok(disk.f_bavail.saturating_mul(disk.f_frsize))
}

impl Snapshots {
    /// Freehand's own data inside the working folder, relative to it. Never staged and never restored.
    pub(super) fn private(&self) -> Result<Vec<String>> {
        let mut found = vec![];
        for path in [&self.home, &self.git_dir] {
            let Ok(path) = path.strip_prefix(&self.workdir) else { continue };
            let path = path.to_str().ok_or_else(|| Error::Failed("cannot exclude a non-UTF-8 folder".into()))?;
            if !path.is_empty() && !found.iter().any(|outer: &String| Path::new(path).starts_with(outer)) {
                found.push(path.to_string());
            }
        }
        Ok(found)
    }

    /// Pathspecs that keep a listing out of that data.
    pub(super) fn apart(&self) -> Result<Vec<String>> {
        Ok(self.private()?.iter().map(|path| format!(":(exclude,literal){path}")).collect())
    }

    fn indexed(&self, warm: bool) -> std::process::Command {
        let mut cmd = self.cmd();
        if warm {
            cmd.env("GIT_INDEX_FILE", self.git_dir.join("warm-index"));
        }
        cmd
    }

    fn list(&self, warm: bool, args: &[&str], specs: &[String]) -> Result<Vec<String>> {
        let out = run(self.indexed(warm).arg("ls-files").args(args).args(["-z", "--"]).args(specs))?;
        if !out.status.success() {
            return git_text(out).map(|_| vec![]);
        }
        let names = std::str::from_utf8(&out.stdout)
            .map_err(|_| Error::Failed("the work folder contains non-UTF-8 filenames".into()))?;
        Ok(names.split_terminator('\0').map(str::to_string).collect())
    }

    /// `warm` fills a separate index ahead of the first turn. `paths` limits the scan to what a restore reads:
    /// unrelated edits wait for the next full checkpoint.
    pub(super) fn stage(&self, warm: bool, paths: Option<&[String]>, budget: u64) -> Result<Staged> {
        let needed = self.limits.free.saturating_add(self.limits.turn.saturating_mul(2));
        if free_space(&self.git_dir)? < needed {
            return Err(Error::Limit("Not enough disk space for a file snapshot.".into()));
        }
        if !self.git_dir.join("HEAD").is_file() {
            self.init()?;
        }
        fs::create_dir_all(self.git_dir.join("info"))?;
        let attributes = self.git_dir.join("info/attributes");
        if !attributes.exists() {
            fs::write(attributes, ATTRIBUTES)?;
        }
        let (cached, own) = (self.git_dir.join("warm-index"), self.git_dir.join("index"));
        // Set once every file of the index has passed the limits.
        let bounded = self.git_dir.join("bounded-index");
        if !bounded.exists() {
            self.upgrade_excludes()?;
        }
        if !warm && cached.is_file() {
            fs::rename(&cached, &own)?;
        }
        let index = if warm { &cached } else { &own };
        if !index.is_file() {
            let _ = fs::remove_file(&bounded);
            self.seed(warm);
        }
        let unchecked = !bounded.exists() && index.is_file();
        let apart = self.apart()?;

        let changed = ["--modified", "--others", "--exclude-standard"];
        let mut changes = BTreeSet::new();
        match paths.filter(|paths| !paths.is_empty() && !unchecked) {
            Some(paths) => {
                for some in paths.chunks(150) {
                    let specs: Vec<_> = some.iter().map(|p| format!(":(literal){p}")).chain(apart.clone()).collect();
                    changes.extend(self.list(warm, &changed, &specs)?);
                }
            }
            None => {
                if index.is_file() {
                    // Remember which files are unchanged, so that the next scan does not read them again.
                    let _ = run(self.indexed(warm).args(["update-index", "-q", "--refresh"]));
                }
                changes.extend(self.list(warm, &changed, &apart)?);
            }
        }
        let mut remove = BTreeSet::new();
        for path in self.private()? {
            // An older index and a borrowed project tree can already hold it.
            remove.extend(self.list(warm, &["--cached"], &[format!(":(literal){path}")])?);
        }
        if unchecked {
            remove.extend(self.list(warm, &["--cached", "--ignored", "--exclude-standard"], &apart)?);
            for path in self.list(warm, &["--cached"], &apart)? {
                let full = self.workdir.join(&path);
                let large = || full.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() > self.limits.file);
                if download(&full) || large() {
                    changes.insert(path);
                }
            }
        }

        let scratch = tempfile::Builder::new().prefix("stage-").tempdir_in(&self.git_dir)?;
        let (mut copies, mut rows) = (vec![], vec![]);
        let mut staged = Staged { left_out: vec![], bytes: 0 };
        for path in changes {
            let path = path.trim_end_matches('/');
            if remove.contains(path) {
                continue;
            }
            let source = self.workdir.join(path);
            let info = match source.symlink_metadata() {
                Ok(info) if !self.behind_link(path) => info,
                Err(e) if !matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                    return Err(Error::Failed(format!("Cannot snapshot {path}: {e}")));
                }
                _ => {
                    remove.insert(path.into());
                    continue;
                }
            };
            let copy = scratch.path().join(copies.len().to_string());
            if info.is_dir() {
                if source.join(".git").symlink_metadata().is_ok() {
                    let head = run(git(&source).args(["rev-parse", "--verify", "-q", "HEAD"])).and_then(git_text);
                    if let Some(head) = head.ok().filter(|id| check_id(id.trim()).is_ok()) {
                        rows.push(format!("160000 {}\t{path}\0", head.trim()));
                        continue;
                    }
                    staged.left_out.push(format!("{path}/"));
                }
                remove.insert(path.into()); // or a file was replaced by a folder
            } else if info.is_symlink() {
                fs::write(copy, fs::read_link(&source)?.as_os_str().as_bytes())?;
                copies.push(("120000", path.to_string()));
            } else {
                let copied = self.copy(&source, &info, &copy, budget.saturating_sub(staged.bytes));
                let copied = copied.map_err(|e| match e {
                    Error::Failed(e) => Error::Failed(format!("Cannot snapshot {path}: {e}")),
                    e => e,
                })?;
                if let Some(size) = copied {
                    staged.bytes += size;
                    let mode = if info.permissions().mode() & 0o100 != 0 { "100755" } else { "100644" };
                    copies.push((mode, path.to_string()));
                } else {
                    staged.left_out.push(path.into());
                    remove.insert(path.into());
                }
            }
        }
        let names: String = (0..copies.len()).map(|i| format!("{i}\n")).collect();
        if !copies.is_empty() {
            // The copies are the work tree here: Git reads the names from its top, which may be around this folder.
            let mut hash = git(scratch.path());
            hash.arg("--git-dir").arg(&self.git_dir).arg("--work-tree").arg(scratch.path());
            hash.args(["hash-object", "-w", "--no-filters", "--stdin-paths"]);
            let ids = git_text(run_with_input(&mut hash, names.as_bytes())?)?;
            if ids.lines().count() != copies.len() {
                return Err(Error::Failed("Git did not save every changed file".into()));
            }
            self.keep_uncommitted(ids.lines())?;
            rows.extend(ids.lines().zip(&copies).map(|(id, (mode, path))| format!("{mode} {id}\t{path}\0")));
        }
        let gone = remove.iter().map(|path| format!("0 {NO_FILE}\t{path}\0"));
        let edits: String = gone.chain(rows).collect();
        if !edits.is_empty() {
            let mut cmd = self.indexed(warm);
            cmd.args(["update-index", "--add", "--replace", "-z", "--index-info"]);
            git_text(run_with_input(&mut cmd, edits.as_bytes())?)?;
        }
        if !warm && !bounded.exists() {
            fs::write(bounded, "")?;
        }
        Ok(staged)
    }

    /// Whether a folder on the way to `path` is a link now. The file behind it is not one of this folder.
    fn behind_link(&self, path: &str) -> bool {
        let parents = Path::new(path).ancestors().skip(1).filter(|p| !p.as_os_str().is_empty());
        parents.into_iter().any(|p| self.workdir.join(p).is_symlink())
    }

    /// None for what is left out: not a regular file, a partial download, too large, or being written right now.
    fn copy(&self, source: &Path, info: &Metadata, target: &Path, left: u64) -> Result<Option<u64>> {
        let size = info.len();
        if !info.is_file() || download(source) || size > self.limits.file {
            return Ok(None);
        }
        if size > left {
            let why = "Changes exceed the file snapshot budget. No partial checkpoint was saved.";
            return Err(Error::Limit(why.into()));
        }
        let opened = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(source);
        let file = match opened {
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
            file => file?,
        };
        if !file.metadata()?.is_file() {
            return Ok(None);
        }
        let mut data = Vec::with_capacity(size as usize + 1);
        file.take(size + 1).read_to_end(&mut data)?;
        if data.len() as u64 != size {
            return Ok(None);
        }
        fs::write(target, data)?;
        Ok(Some(size))
    }

    /// Older versions added a pattern for every file over 1 MiB. Keep a list that is not Freehand's.
    fn upgrade_excludes(&self) -> Result<()> {
        let path = self.git_dir.join("info/exclude");
        let old = fs::read(&path).unwrap_or_default();
        let old = String::from_utf8_lossy(&old);
        match old.split_once(IGNORE) {
            None => OpenOptions::new().create(true).append(true).open(path)?.write_all(IGNORE.as_bytes())?,
            Some((before, after)) if !after.is_empty() && after.lines().all(|line| line.starts_with('/')) => {
                fs::write(path, format!("{before}{IGNORE}"))?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Start from the project's last commit: its unchanged files are borrowed, not copied. Only a head start, so a
    /// project without a commit, or one this store cannot read, is scanned as an ordinary folder.
    fn seed(&self, warm: bool) {
        if !self.git_dir.join("objects/info/alternates").is_file() {
            return;
        }
        let tree = run(git(&self.workdir).args(["rev-parse", "--verify", "-q", "HEAD:./"])).and_then(git_text);
        if let Some(tree) = tree.ok().filter(|id| check_id(id.trim()).is_ok()) {
            let _ = run(self.indexed(warm).args(["read-tree", tree.trim()]));
        }
    }
}

pub(super) fn objects(workdir: &Path, common: &str) -> PathBuf {
    workdir.join(OsStr::new(common.trim())).join("objects")
}
