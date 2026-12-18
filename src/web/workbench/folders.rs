//! Keep session ownership independent of whether a workspace has made it into the sidebar yet.
use super::*;
use crate::{mcp, web::files};
use std::io;
use std::os::unix::fs::{symlink, OpenOptionsExt};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

pub(super) fn inside(root: &Path, raw: &str) -> Result<PathBuf> {
    if raw.chars().any(|c| c < ' ') {
        return Err(problem(400, "Invalid path."));
    }
    let root = root.canonicalize()?;
    let path = root.join(raw).canonicalize().map_err(|_| problem(404, "That path no longer exists."))?;
    if !path.starts_with(&root) {
        return Err(problem(403, "That path is outside this working folder."));
    }
    Ok(path)
}

pub(super) fn listing(root: &Path, raw: &str) -> Result<Value> {
    let root = root.canonicalize()?;
    let dir = inside(&root, raw)?;
    if !dir.is_dir() {
        return Err(problem(400, "Select a directory."));
    }
    struct EntryRow {
        is_file: bool,
        lower: String,
        name: String,
        path: PathBuf,
        bytes: u64,
        modified: f64,
        symlink: bool,
    }
    let mut rows = vec![];
    for entry in fs::read_dir(&dir)?.flatten() {
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        let path = entry.path();
        let symlink = ft.is_symlink();
        if symlink && !path.canonicalize().is_ok_and(|p| p.starts_with(&root)) {
            continue;
        }
        let Ok(m) = (if symlink { path.metadata() } else { entry.metadata() }) else { continue };
        let modified = m.modified().unwrap_or(UNIX_EPOCH).duration_since(UNIX_EPOCH).unwrap_or_default();
        let name_str = name.to_string_lossy().into_owned();
        let lower = name_str.to_lowercase();
        rows.push(EntryRow {
            is_file: !m.is_dir(),
            lower,
            name: name_str,
            path,
            bytes: m.len(),
            modified: modified.as_secs_f64(),
            symlink,
        });
    }
    let cmp = |a: &EntryRow, b: &EntryRow| a.is_file.cmp(&b.is_file).then_with(|| a.lower.cmp(&b.lower));
    if rows.len() > 2000 {
        rows.select_nth_unstable_by(2000, cmp);
        rows.truncate(2000);
    }
    rows.sort_unstable_by(cmp);
    let cut = rows.len() == 2000;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({"name":r.name,"path":r.path,"directory":!r.is_file,
                "bytes":r.bytes,"modified":util::float(r.modified),"symlink":r.symlink})
        })
        .collect();
    Ok(json!({"root":root,"folder":dir,"items":items,"cut":cut}))
}

pub(super) fn csv(root: &Path, raw: &str) -> Result<Value> {
    let path = inside(root, raw)?;
    let data = files::read(&path, 2_000_000, "CSV preview is limited to 2 MB.")
        .map_err(|_| problem(400, "CSV preview is limited to 2 MB."))?;
    let text = std::str::from_utf8(&data).map_err(|_| problem(400, "CSV must be UTF-8 encoded."))?;
    let mut out = json!({"path":path});
    let tsv = path.extension().is_some_and(|v| v.eq_ignore_ascii_case("tsv"));
    files::documents::csv_rows(&mut out, text.trim_start_matches('\u{feff}'), tsv)?;
    Ok(out)
}

fn dirs(base: &str) -> Vec<PathBuf> {
    let root = auth::home().join(base);
    if root.is_symlink() {
        return vec![];
    }
    let mut dirs = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()))
        .collect::<Vec<_>>();
    dirs.sort();
    dirs
}

fn name(path: &Path) -> &str {
    path.file_name().and_then(|s| s.to_str()).unwrap_or("")
}

pub(super) fn records(trash: bool) -> Vec<session::Info> {
    dirs(if trash { "trash" } else { "sessions" })
        .iter()
        .filter_map(|p| {
            if p.join("session.json").is_symlink() {
                return None;
            }
            session::info(p)
        })
        .collect()
}

fn owners() -> Vec<(PathBuf, Value)> {
    let mut found = vec![];
    for trash in [false, true] {
        for info in records(trash) {
            if let Some(cwd) = info.cwd() {
                let path = PathBuf::from(cwd);
                found.push((
                    path.canonicalize().unwrap_or(path),
                    json!({"id":name(&info.path),"title":info.title,"trash":trash}),
                ));
            }
        }
    }
    found
}

pub(super) fn trash() -> Value {
    let items = records(true)
        .iter()
        .map(|i| {
            json!({"id":name(&i.path),"title":i.title,"cwd":i.cwd(),
        "updated":i.updated})
        })
        .collect::<Vec<_>>();
    json!({"items":items})
}

pub(super) fn workspaces() -> Result<Value> {
    let all = owners();
    let mut items = vec![];
    for path in dirs("workspaces") {
        let path = path.canonicalize()?;
        let refs = all.iter().filter(|(p, _)| p == &path).map(|(_, v)| v).collect::<Vec<_>>();
        let (bytes, count) = crate::util::inventory(&path, 200_000);
        items.push(json!({"id":name(&path),"path":path,"bytes":bytes,"files":count,
            "partial":count>=200_000,"owners":refs}));
    }
    Ok(json!({"items":items,"free":free_space()}))
}

fn owned_dir(base: &str, d: &Value) -> Result<PathBuf> {
    let id = s(d, "id");
    let root = auth::home().join(base);
    if !mcp::valid_name(id) || root.is_symlink() {
        return Err(problem(400, "Invalid entry."));
    }
    let path = root.join(id);
    if !path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err(problem(404, "That path no longer exists."));
    }
    Ok(path.canonicalize()?)
}

pub(super) fn trash_action(action: &str, d: &Value) -> Result<Value> {
    let path = owned_dir("trash", d)?;
    let id = s(d, "id");
    if !path.join("session.json").symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err(problem(400, "Not a session."));
    }
    if live::locked(&path) {
        return Err(problem(409, "A session is working in this folder."));
    }
    if action == "restore" {
        let target = session::sessions_dir().join(id);
        fs::create_dir_all(session::sessions_dir())?;
        move_new(&path, &target)?;
        return Ok(json!({"id":id}));
    }
    if d["confirm"] != id {
        return Err(problem(400, "Type the session ID to permanently delete it."));
    }
    fs::remove_dir_all(path)?;
    Ok(json!({"ok":true}))
}

pub(super) fn move_new(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
    let result = {
        use rustix::fs::{renameat_with, RenameFlags, CWD};
        renameat_with(CWD, src, CWD, dst, RenameFlags::NOREPLACE).map_err(io::Error::from)
    };
    #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
    let result =
        if dst.symlink_metadata().is_ok() { Err(io::ErrorKind::AlreadyExists.into()) } else { fs::rename(src, dst) };
    result.map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => {
            problem(409, "The destination already exists. Choose a new name; nothing was overwritten.")
        }
        io::ErrorKind::CrossesDevices => problem(409, "These folders are on different volumes. Choose Copy instead."),
        _ => e.into(),
    })
}

fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = src.symlink_metadata()?;
    if meta.is_symlink() {
        symlink(fs::read_link(src)?, dst)?;
    } else if meta.is_dir() {
        fs::create_dir(dst)?;
        for child in fs::read_dir(src)? {
            let child = child?;
            if child.file_name() != ".git" {
                copy_tree(&child.path(), &dst.join(child.file_name()))?;
            }
        }
        fs::set_permissions(dst, meta.permissions())?;
    } else if meta.is_file() {
        let mut file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(src)?;
        let mut copy = fs::File::create_new(dst)?;
        io::copy(&mut file, &mut copy)?;
        copy.set_permissions(meta.permissions())?;
    } else {
        return Err(io::Error::other("Only regular files, directories and symlinks can be copied."));
    }
    Ok(())
}

impl Hub {
    pub(super) fn cleanup_workspace(&self, d: &Value) -> Result<Value> {
        let path = owned_dir("workspaces", d)?;
        if d["confirm"] != name(&path) {
            return Err(problem(400, "Type the workspace ID to confirm removal."));
        }
        if owners().iter().any(|(p, _)| p == &path) {
            return Err(problem(
                409,
                "This workspace is still owned by sessions (including Trash). \
                Restore or remove them first.",
            ));
        }
        self.idle_folder(&path)?;
        self.terminals.movable(&path)?;
        fs::remove_dir_all(path)?;
        Ok(json!({"ok":true}))
    }

    pub(super) fn save_copy(&self, c: &Conversation, cwd: &Path, d: &Value, promote: bool) -> Result<Value> {
        self.idle_folder(cwd)?;
        let src = inside(cwd, s(d, "path"))?;
        let dest = sidebar::expand(s(d, "destination"));
        if !dest.is_absolute() || dest.file_name().is_none() {
            return Err(problem(400, "Choose an absolute destination path."));
        }
        let parent = dest
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .filter(|p| p.is_dir())
            .ok_or_else(|| problem(400, "The destination's parent folder does not exist."))?;
        let target = parent.join(dest.file_name().unwrap());
        if target.symlink_metadata().is_ok() {
            return Err(problem(409, "The destination already exists. Choose a new name; nothing was overwritten."));
        }
        if target.starts_with(&src) {
            return Err(problem(400, "Choose a destination outside the source."));
        }
        if promote {
            if !session::info(&c.dir).is_some_and(|i| i.project().is_none()) {
                return Err(problem(400, "Only No project workspaces can be moved here."));
            }
            if src != cwd {
                return Err(problem(400, "Move the whole workspace, not a subdirectory."));
            }
        }
        let moving = promote && d["move"] == true;
        if moving {
            self.terminals.movable(cwd)?;
            if d["confirm"] != true {
                return Err(problem(400, "Confirm moving the files; the old conversation stays in place."));
            }
            if owners().iter().filter(|(p, _)| p == cwd).count() != 1 {
                return Err(problem(
                    409,
                    "This workspace is shared with another conversation or Trash entry. \
                    Copy it instead, so the other conversation keeps its files.",
                ));
            }
            if cwd.join(".git").is_file() {
                return Err(problem(409, "This is a linked worktree. Manage its location in Git instead."));
            }
            move_new(cwd, &target)?;
            if let Err(e) = fs::create_dir(cwd) {
                let _ = move_new(&target, cwd);
                return Err(e.into());
            }
        } else {
            let scratch = tempfile::tempdir_in(parent)?;
            let staging = scratch.path().join("copy");
            copy_tree(&src, &staging)?;
            move_new(&staging, &target)?;
        }
        if promote {
            projects::list_project(&target, true).map_err(Error::refused)?;
            return Ok(json!({"path":target,"needs_trust":true,"original_kept":!moving}));
        }
        Ok(json!({"path":target}))
    }
}

pub(super) fn editor(cwd: &Path, d: &Value, edit: bool) -> Result<Value> {
    let mut cmd = if edit {
        let editor = d["editor"].as_str().unwrap_or("code");
        if !matches!(editor, "code" | "cursor" | "windsurf" | "zed") {
            return Err(problem(400, "Choose a supported editor."));
        }
        let target = inside(cwd, s(d, "path"))?;
        let line = d["line"].as_i64().or_else(|| s(d, "line").parse().ok()).unwrap_or(1).max(1);
        let mut cmd = Command::new(editor);
        if target.is_file() && editor != "zed" {
            cmd.arg("--goto").arg(format!("{}:{line}", target.display()));
        } else {
            cmd.arg(target);
        }
        cmd
    } else {
        let mut cmd = Command::new(if cfg!(target_os = "macos") { "/usr/bin/open" } else { "xdg-open" });
        cmd.arg(cwd);
        cmd
    };
    if !crate::process::capture(cmd.current_dir(cwd), &[], Duration::from_secs(20), 4096)
        .is_ok_and(|o| o.status.success())
    {
        return Err(problem(409, "The operation failed. Check that the application is installed."));
    }
    Ok(json!({"ok":true}))
}
