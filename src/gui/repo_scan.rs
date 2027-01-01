//! Import local Git working trees without starting conversations or changing folder trust.
use super::*;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

impl App {
    pub(super) fn scan_repos(&mut self) {
        let Some(root) = rfd::FileDialog::new().set_title("Choose a folder to scan for Git repositories").pick_folder()
        else {
            return;
        };
        // A temporary draft's cwd alone doesn't keep a project on the sidebar.
        let listed = store::projects(&self.sessions, &self.settings.projects, None);
        let known = listed.into_iter().filter_map(|p| p.path).collect();
        let hidden = self.settings.projects.hidden.iter().map(PathBuf::from).collect();
        self.dialog = Some(Dialog::Repos(Picker::start(root, known, hidden, self.notify.clone())));
    }
}

struct Repo {
    path: String,
    selected: bool,
}

#[derive(Default)]
struct Results {
    repos: Vec<Repo>,
    existing: usize,
    worktrees: usize,
    skipped: usize,
}

enum Folder {
    Ordinary,
    Repo,
    LinkedWorktree,
}

fn classify(dir: &Path) -> io::Result<Folder> {
    let marker = dir.join(".git");
    let meta = match marker.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Folder::Ordinary),
        Err(e) => return Err(e),
    };
    if meta.is_dir() {
        return Ok(Folder::Repo);
    }
    if !meta.is_file() {
        return Ok(Folder::Ordinary);
    }
    // Submodules also use a .git file. Only linked checkouts point into worktrees/<id>.
    // Inspect the pointer without following it outside the selected tree.
    let mut bytes = Vec::new();
    std::fs::File::open(marker)?.take(8192).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let Some(target) = text.trim_end().strip_prefix("gitdir: ") else { return Ok(Folder::Ordinary) };
    if Path::new(target).parent().is_some_and(|p| p.ends_with("worktrees")) {
        Ok(Folder::LinkedWorktree)
    } else {
        Ok(Folder::Repo)
    }
}

fn scan(root: &Path, known: &HashSet<PathBuf>, hidden: &HashSet<PathBuf>, cancel: &AtomicBool) -> Results {
    let mut found = Results::default();
    let mut stack = vec![root.to_owned()];
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let kind = match classify(&dir) {
            Ok(Folder::LinkedWorktree) => {
                found.worktrees += 1;
                continue;
            }
            Ok(kind) => kind,
            Err(_) => {
                found.skipped += 1;
                continue;
            }
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            found.skipped += 1;
            continue;
        };
        if matches!(kind, Folder::Repo) {
            if known.contains(&dir) {
                found.existing += 1;
            } else if let Some(path) = dir.to_str() {
                found.repos.push(Repo { path: path.to_owned(), selected: !hidden.contains(&dir) });
            } else {
                found.skipped += 1;
            }
        }
        for entry in entries {
            if cancel.load(Ordering::Relaxed) {
                return found;
            }
            let Ok((entry, kind)) = entry.and_then(|e| e.file_type().map(|kind| (e, kind))) else {
                found.skipped += 1;
                continue;
            };
            // DirEntry::file_type doesn't follow symlinks.
            if kind.is_dir()
                && !matches!(
                    entry.file_name().to_str(),
                    Some(
                        ".git"
                            | "node_modules"
                            | ".venv"
                            | "venv"
                            | "target"
                            | "dist"
                            | "build"
                            | "out"
                            | "coverage"
                            | "__pycache__"
                            | ".pytest_cache"
                            | ".mypy_cache"
                            | ".tox"
                            | ".next"
                            | ".nuxt"
                            | ".svelte-kit"
                            | ".turbo"
                            | ".parcel-cache"
                            | ".cache"
                            | ".gradle"
                            | ".terraform"
                            | ".idea"
                            | ".vscode"
                            | "Pods"
                            | "DerivedData"
                            | "vendor"
                            | ".cargo"
                            | ".rustup"
                            | ".Trash"
                            | "Library"
                    )
                )
            {
                stack.push(entry.path());
            }
        }
    }
    found.repos.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

pub(super) struct Picker {
    root: PathBuf,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Results>,
    results: Option<Results>,
}

impl Drop for Picker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Picker {
    pub(super) fn start(root: PathBuf, known: HashSet<PathBuf>, hidden: HashSet<PathBuf>, notify: Notify) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let picker = Self { root: root.clone(), cancel: cancel.clone(), rx, results: None };
        std::thread::spawn(move || {
            if tx.send(scan(&root, &known, &hidden, &cancel)).is_ok() {
                notify();
            }
        });
        picker
    }

    pub(super) fn selected(&self) -> Vec<&str> {
        // The sidebar shows the most recently added project first.
        self.results.iter().flat_map(|r| r.repos.iter().rev()).filter(|r| r.selected).map(|r| r.path.as_str()).collect()
    }

    pub(super) fn show(&mut self, ui: &mut Ui, p: &Palette) -> bool {
        ui.set_width(500.);
        title(ui, "Add Git repositories as projects", p);
        let path = self.root.to_string_lossy();
        let label = RichText::new(short_path(&path)).font(theme::mono(12.)).color(p.muted);
        ui.add(egui::Label::new(label).truncate()).on_hover_text(path.as_ref());
        ui.add_space(10.);
        if self.results.is_none() {
            match self.rx.try_recv() {
                Ok(results) => self.results = Some(results),
                Err(TryRecvError::Empty) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        body(ui, "Scanning for Git repositories…", p);
                    });
                }
                Err(TryRecvError::Disconnected) => body(ui, "The scan stopped unexpectedly.", p),
            }
        }
        let mut add = false;
        let mut count = 0;
        if let Some(results) = &mut self.results {
            let repos = &mut results.repos;
            if !repos.is_empty() {
                ui.horizontal(|ui| {
                    let n = repos.iter().filter(|r| r.selected).count();
                    body(ui, &format!("{n} of {} selected", repos.len()), p);
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        for (label, on) in [("Clear all", false), ("Select all", true)] {
                            if ui.link(RichText::new(label).font(theme::font(13.)).color(p.soft)).clicked() {
                                for repo in &mut *repos {
                                    repo.selected = on;
                                }
                            }
                        }
                    });
                });
                hairline(ui, p);
                let room = (ui.ctx().content_rect().height() - 260.).clamp(80., 370.);
                overlay_scroll(room).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 6.;
                    for repo in &mut *repos {
                        let name = Path::new(&repo.path)
                            .strip_prefix(&self.root)
                            .ok()
                            .and_then(Path::to_str)
                            .filter(|name| !name.is_empty())
                            .unwrap_or(&repo.path);
                        let text = RichText::new(name).font(theme::font(13.)).color(p.ink);
                        ui.checkbox(&mut repo.selected, text).on_hover_text(&repo.path);
                    }
                });
                hairline(ui, p);
                count = repos.iter().filter(|r| r.selected).count();
            } else if results.existing > 0 {
                body(ui, "All repositories found are already in Projects.", p);
            } else if results.skipped == 0 && results.worktrees == 0 {
                body(ui, "No Git repositories found in this folder or its subfolders.", p);
            }
            if results.existing > 0 && !repos.is_empty() {
                body(ui, &format!("Already in Projects: {}", results.existing), p);
            }
            if results.worktrees > 0 && repos.is_empty() && results.existing == 0 {
                body(ui, "No projects to add. Linked Git worktrees are skipped.", p);
            }
            if results.skipped > 0 {
                body(ui, &format!("Unreadable files or folders skipped: {}", results.skipped), p);
            }
        }
        ui.add_space(10.);
        button_row(ui, |ui| {
            if self.results.as_ref().is_some_and(|r| !r.repos.is_empty()) {
                let label = if count == 1 { "Add 1 project".into() } else { format!("Add {count} projects") };
                ui.add_enabled_ui(count > 0, |ui| add = button(ui, &label, true, p));
            }
            if button(ui, "Cancel", false, p) {
                ui.close();
            }
        });
        add
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn scan_skips_linked_worktrees_and_their_contents_but_keeps_nested_repos_and_submodules() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for path in [
            ".git/internal/.git",
            "org/api/.git",
            "known/.git",
            "node_modules/lib/.git",
            "worktree/nested/.git",
            "submodule",
            "linked/inner/.git",
        ] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        fs::write(root.join("worktree/.git"), "gitdir: ../.git/worktrees/worktree\n").unwrap();
        let gitdir = root.join(".git/worktrees/linked");
        fs::write(root.join("linked/.git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        fs::write(root.join("submodule/.git"), "gitdir: ../.git/modules/submodule\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("org"), root.join("alias")).unwrap();
        let known = HashSet::from([root.join("known")]);
        let hidden = HashSet::from([root.join("org/api")]);
        let results = scan(root, &known, &hidden, &AtomicBool::new(false));
        let paths: Vec<_> = results.repos.iter().map(|r| (PathBuf::from(&r.path), r.selected)).collect();
        assert_eq!(paths, [(root.to_owned(), true), (root.join("org/api"), false), (root.join("submodule"), true)]);
        assert_eq!((results.existing, results.skipped, results.worktrees), (1, 0, 2));
        let direct = scan(&root.join("worktree"), &known, &hidden, &AtomicBool::new(false));
        assert!(direct.repos.is_empty());
        assert!(scan(root, &known, &hidden, &AtomicBool::new(true)).repos.is_empty());
        assert_eq!(scan(&root.join("missing"), &known, &hidden, &AtomicBool::new(false)).skipped, 1);
    }
}
