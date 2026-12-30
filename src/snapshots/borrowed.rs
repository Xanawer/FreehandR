//! Git can reuse an object from the project even if it is only there because someone staged a file once.
//! Keep our own copies of those blobs so the project's next prune cannot break undo.
use super::{check_id, git, git_text, run, run_with_input, Error, Result, Snapshots, LIMIT};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

type Ids = BTreeSet<String>;

fn lines(ids: &Ids) -> String {
    ids.iter().map(|oid| format!("{oid}\n")).collect()
}

impl Snapshots {
    fn borrowed(&self, ids: &Ids) -> Result<Ids> {
        let path = self.git_dir.join("objects/info/alternates");
        if ids.is_empty() || !path.try_exists()? {
            return Ok(Ids::new());
        }
        let file = fs::read_to_string(path)?;
        let objects = std::path::Path::new(file.trim_end_matches(['\n', '\r']));
        if !objects.is_absolute() || !objects.is_dir() {
            return Err(Error::Failed("The project's Git objects are unavailable.".into()));
        }
        let mut cmd = self.cmd();
        cmd.env("GIT_OBJECT_DIRECTORY", objects).args(["cat-file", "--batch-check=%(objectname) %(objecttype)"]);
        let rows = git_text(run_with_input(&mut cmd, lines(ids).as_bytes())?)?;
        if rows.lines().count() != ids.len() {
            return Err(Error::Failed("Could not check all borrowed objects.".into()));
        }
        Ok(rows
            .lines()
            .filter(|row| !row.ends_with(" missing"))
            .filter_map(|row| row.split_once(' ').map(|(oid, _)| oid.to_string()))
            .collect())
    }

    pub(super) fn keep_uncommitted<'a>(&self, ids: impl Iterator<Item = &'a str>) -> Result<()> {
        let mut borrowed = self.borrowed(&ids.map(String::from).collect())?;
        if borrowed.is_empty() {
            return Ok(());
        }
        // Committed files remain borrowed. A new repository or folder may have no HEAD yet.
        let head = run(git(&self.workdir).args(["rev-parse", "--verify", "-q", "HEAD:./"]))?;
        if head.status.success() {
            let tree = git_text(head)?;
            check_id(tree.trim())?;
            let rows = self.git(&["ls-tree", "-r", "-z", "--full-tree", tree.trim()])?;
            for row in rows.split_terminator('\0') {
                if let Some(id) = row.split_whitespace().nth(2) {
                    borrowed.remove(id);
                }
            }
        }
        self.protect(&borrowed)?;
        Ok(())
    }

    // A loose copy alone would be discarded by our own Git cleanup if the project still has it.
    fn protect(&self, ids: &Ids) -> Result<Option<PathBuf>> {
        if ids.is_empty() {
            return Ok(None);
        }
        let packs = self.git_dir.join("objects/pack");
        let mut cmd = self.cmd();
        cmd.args(["-c", "pack.threads=2", "-c", "pack.windowMemory=64m", "pack-objects", "-q"]).arg(packs.join("pack"));
        let name = git_text(run_with_input(&mut cmd, lines(ids).as_bytes())?)?;
        let name = name.trim();
        check_id(name)?;
        let marker = packs.join(format!("pack-{name}.keep"));
        if !marker.exists() {
            fs::OpenOptions::new().write(true).create_new(true).open(&marker)?;
        }
        Ok(Some(marker))
    }

    /// Include previously local objects now also staged in the project. Read every index before dropping
    /// a single protection marker. A timeout or damaged index must stop cleanup.
    pub(super) fn keep_live(&self, commits: &Ids) -> Result<()> {
        let objects = self.git_dir.join("objects");
        if !objects.join("info/alternates").try_exists()? {
            return Ok(());
        }
        let mut markers = vec![];
        let mut own = Ids::new();
        for entry in fs::read_dir(objects.join("pack"))? {
            let path = entry?.path();
            if !super::name(&path).starts_with("pack-") {
                continue;
            }
            match path.extension().and_then(|s| s.to_str()) {
                Some("keep") => markers.push(path),
                Some("idx") if !commits.is_empty() => {
                    if path.metadata()?.len() > LIMIT as u64 {
                        return Err(Error::Failed("The snapshot pack index is too large.".into()));
                    }
                    let out = git_text(run_with_input(self.cmd().arg("show-index"), &fs::read(path)?)?)?;
                    for line in out.lines() {
                        let oid = line.split_whitespace().nth(1).unwrap_or_default();
                        check_id(oid)?;
                        own.insert(oid.to_string());
                    }
                }
                _ => {}
            }
        }
        if !commits.is_empty() {
            let mut walk = self.cmd();
            walk.args(["rev-list", "--objects", "--no-walk", "--no-object-names", "--missing=allow-any", "--stdin"]);
            let reachable = git_text(run_with_input(&mut walk, lines(commits).as_bytes())?)?;
            let mut needed = Ids::new();
            for oid in reachable.lines() {
                check_id(oid)?;
                if own.contains(oid) || objects.join(&oid[..2]).join(&oid[2..]).try_exists()? {
                    needed.insert(oid.to_string());
                }
            }
            own = self.borrowed(&needed)?;
        }
        let kept = self.protect(&own)?;
        for mark in markers {
            if Some(&mark) != kept.as_ref() {
                fs::remove_file(mark)?;
            }
        }
        Ok(())
    }
}
