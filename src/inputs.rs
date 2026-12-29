//! Project file completion and the contents behind the input box's paste and image placeholders.

use crate::process::capture;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const MAX_FILES: usize = 20_000;
const SKIP: &[&str] = &["node_modules", "venv", "__pycache__", "dist", "build", "target"];

struct Entry {
    path: String,
    lower: String,
    base_start: usize,
    char_len: usize,
    is_dir: bool,
}

impl Entry {
    fn new(path: String) -> Self {
        let is_dir = path.ends_with('/');
        let char_len = if path.is_ascii() { path.len() } else { path.chars().count() };
        let lower = path.trim_end_matches('/').to_lowercase();
        let base_start = lower.rfind('/').map_or(0, |i| i + 1);
        Self { path, lower, base_start, char_len, is_dir }
    }
}

pub struct FileIndex {
    root: PathBuf,
    loaded: Option<Instant>,
    entries: Vec<Entry>,
    refreshing: Option<mpsc::Receiver<Vec<Entry>>>,
    /// Folders the person added. Their files go by their whole path.
    more: Vec<FileIndex>,
}

fn generated(path: &str) -> bool {
    path.ends_with(".pyc")
        || path.ends_with(".pyo")
        || path.ends_with(".DS_Store")
        || path
            .split('/')
            .any(|p| matches!(p, "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache" | "node_modules"))
}

impl FileIndex {
    pub fn new(root: &Path) -> Self {
        Self { root: root.to_owned(), loaded: None, entries: Vec::new(), refreshing: None, more: vec![] }
    }

    pub fn add_roots(&mut self, roots: impl Iterator<Item = PathBuf>) {
        self.more.extend(roots.map(|root| Self::new(&root)));
    }

    pub(crate) fn scan(&self) -> Vec<String> {
        scan_root(&self.root)
    }

    fn build_entries(files: Vec<String>, include_dirs: bool) -> Vec<Entry> {
        if !include_dirs {
            return files.into_iter().map(Entry::new).collect();
        }
        let mut dirs_seen: HashSet<&str> = HashSet::new();
        for p in &files {
            for (i, _) in p.match_indices('/') {
                dirs_seen.insert(&p[..=i]);
            }
        }
        let dir_strings: Vec<String> = dirs_seen.into_iter().map(str::to_owned).collect();
        let mut entries = Vec::with_capacity(files.len() + dir_strings.len());
        entries.extend(files.into_iter().map(Entry::new));
        entries.extend(dir_strings.into_iter().map(Entry::new));
        entries
    }

    fn poll_refresh(&mut self) {
        let Some(rx) = &self.refreshing else { return };
        match rx.try_recv() {
            Ok(entries) => {
                self.entries = entries;
                self.loaded = Some(Instant::now());
                self.refreshing = None;
            }
            Err(mpsc::TryRecvError::Disconnected) => self.refreshing = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn start_refresh(&mut self, include_dirs: bool) {
        if self.refreshing.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let root = self.root.clone();
        self.refreshing = Some(rx);
        let _ = std::thread::Builder::new().name("freehand-files".into()).spawn(move || {
            let files = scan_root(&root);
            let _ = tx.send(Self::build_entries(files, include_dirs));
        });
    }

    /// File paths only for web `@` completion, ranked by basename match, basename prefix, and length.
    pub(crate) fn web_matches(&mut self, query: &str) -> Vec<String> {
        self.poll_refresh();
        if self.loaded.is_none() {
            let files = self.scan();
            self.entries = Self::build_entries(files, false);
            self.loaded = Some(Instant::now());
        } else if self.loaded.is_some_and(|t| t.elapsed() > Duration::from_secs(10)) {
            self.start_refresh(false);
        }
        let q = query.to_lowercase();
        let mut hits: Vec<(bool, bool, usize, usize)> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, e)| {
                if e.is_dir || !e.lower.contains(&q) {
                    return None;
                }
                let base = &e.lower[e.base_start..];
                Some((!base.contains(&q), !base.starts_with(&q), e.char_len, idx))
            })
            .collect();
        let keep = hits.len().min(30);
        if hits.len() > 30 {
            hits.select_nth_unstable(30);
            hits.truncate(30);
        }
        hits[..keep].sort_unstable();
        hits.into_iter().map(|(_, _, _, idx)| self.entries[idx].path.clone()).collect()
    }

    /// File and directory paths ranked by path prefix, basename prefix, basename, path and finally subsequence.
    pub fn matches(&mut self, query: &str) -> Vec<(String, String)> {
        self.poll_refresh();
        if self.loaded.is_none() {
            let files = self.scan();
            self.entries = Self::build_entries(files, true);
            self.loaded = Some(Instant::now());
        } else if self.loaded.is_some_and(|t| t.elapsed() > Duration::from_secs(15)) {
            self.start_refresh(true);
        }
        let q = query.to_lowercase();
        let q_ascii = q.is_ascii();
        let qb = q.as_bytes();
        let mut scored: Vec<(u8, usize, &str, bool)> = self
            .entries
            .iter()
            .filter_map(|e| {
                let p = e.lower.as_str();
                let base = &p[e.base_start..];
                let rank = if p.starts_with(&q) {
                    0
                } else if base.starts_with(&q) {
                    1
                } else if base.contains(&q) {
                    2
                } else if p.contains(&q) {
                    3
                } else if q_ascii {
                    let mut hay = p.as_bytes();
                    let mut matched = true;
                    for &needle in qb {
                        if let Some(pos) = hay.iter().position(|&b| b == needle) {
                            hay = &hay[pos + 1..];
                        } else {
                            matched = false;
                            break;
                        }
                    }
                    if !matched {
                        return None;
                    }
                    4
                } else {
                    let mut chars = p.chars();
                    if !q.chars().all(|ch| chars.any(|c| c == ch)) {
                        return None;
                    }
                    4
                };
                Some((rank, e.char_len, e.path.as_str(), e.is_dir))
            })
            .collect();
        if scored.len() > 30 {
            scored.select_nth_unstable_by(30, |a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
            scored.truncate(30);
        }
        scored.sort_unstable_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
        let detail = |is_dir| if is_dir { "folder" } else { "" }.to_string();
        let mut found: Vec<_> = scored.into_iter().map(|(_, _, p, is_dir)| (p.to_owned(), detail(is_dir))).collect();
        for folder in &mut self.more {
            let base = format!("{}/", folder.root.display());
            let short = folder.root.file_name().map(|n| format!("{}/", n.to_string_lossy())).unwrap_or_default();
            let asked = query.strip_prefix(&base).or_else(|| query.strip_prefix(&short)).unwrap_or(query).to_string();
            found.extend(folder.matches(&asked).into_iter().map(|(p, detail)| (base.clone() + &p, detail)));
        }
        found.truncate(30);
        found
    }
}

fn scan_root(root: &Path) -> Vec<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(root).args(["-c", "core.fsmonitor=false", "ls-files", "-z", "-co", "--exclude-standard"]);
    if let Ok(output) = capture(&mut cmd, &[], Duration::from_secs(5), 32 * 1024 * 1024) {
        if output.status.success() {
            return output
                .stdout
                .split_inclusive(|&c| c == 0)
                .filter_map(|part| std::str::from_utf8(part.strip_suffix(&[0])?).ok())
                .filter(|s| !s.is_empty() && !generated(s))
                .take(MAX_FILES)
                .map(String::from)
                .collect();
        }
    }
    let mut dirs = vec![root.to_owned()];
    let mut files = vec![];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = dir.read_dir() else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if kind.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !name.starts_with('.') && !SKIP.contains(&name.as_ref()) {
                    dirs.push(path);
                }
            } else if let Ok(rel) = path.strip_prefix(root) {
                let name = rel.to_string_lossy();
                if !generated(&name) {
                    files.push(name.into_owned());
                    if files.len() >= MAX_FILES {
                        return files;
                    }
                }
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn git_completion_respects_ignores_and_ranks_the_basename_before_a_substring() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        assert!(Command::new("git").args(["init", "-q"]).arg(root).status().unwrap().success());
        fs::write(root.join(".gitignore"), "out/\n").unwrap();
        for sub in ["out", "src", "src/nested"] {
            fs::create_dir(root.join(sub)).unwrap();
        }
        for file in ["src/main.rs", "src/domain.rs", "out/main.bin", "src/nested/世界.txt", "src/skip.pyc"] {
            fs::write(root.join(file), "").unwrap();
        }
        let mut idx = FileIndex::new(root);
        let names = |v: Vec<(String, String)>| v.into_iter().map(|p| p.0).collect::<Vec<_>>();
        assert_eq!(names(idx.matches("main")), ["src/main.rs", "src/domain.rs"]);
        assert_eq!(names(idx.matches("srcmn"))[0], "src/main.rs");
        assert_eq!(names(idx.matches("世")), ["src/nested/世界.txt"]);
        assert!(idx.matches("skip").is_empty());
        assert_eq!(idx.matches("nested")[0], ("src/nested/".into(), "folder".into()));
    }

    #[test]
    fn a_plain_directory_skips_dependencies_hidden_subtrees_and_symlink_loops() {
        let d = tempfile::tempdir().unwrap();
        for sub in ["node_modules", "target", ".config"] {
            let path = d.path().join(sub);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("hidden"), "").unwrap();
        }
        fs::write(d.path().join("visible"), "").unwrap();
        std::os::unix::fs::symlink(d.path(), d.path().join("loop")).unwrap();
        let mut idx = FileIndex::new(d.path());
        assert!(idx.matches("hidden").is_empty());
        assert_eq!(idx.matches("vis").len(), 1);
    }
}

pub(crate) mod attachments;
mod history;
mod shell;
pub use attachments::{find_images, image_limit, size_text, span, store_image, Drafts, Message};
pub use history::{append_history, history};
pub use shell::Shell;

impl FileIndex {
    pub fn root(&self) -> &Path {
        &self.root
    }
}
