//! Offline checks and retention rules for the shared Freehand home.
use super::*;
use crate::{process, snapshots};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

pub(super) fn days(text: &str) -> Result<f64, String> {
    text.parse::<f64>().ok().filter(|v| v.is_finite()).ok_or_else(|| "expected a finite number of days".into())
}

fn size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut n = bytes as f64;
    for unit in ["KB", "MB", "GB"] {
        n /= 1024.;
        if n < 1024. || unit == "GB" {
            return format!("{n:.1} {unit}");
        }
    }
    unreachable!()
}

fn proxy(value: &str) -> String {
    let Some(at) = value.rfind('@') else { return value.to_owned() };
    let scheme = value[..at].split_once("://").map(|(name, _)| name).filter(|s| {
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"+.-".contains(&c))
    });
    let prefix = scheme.map_or("", |s| &value[..s.len() + 3]);
    format!("{prefix}***{}", &value[at..])
}

pub(super) fn doctor() -> i32 {
    let mut failed = false;
    let mut row = |ok: Option<bool>, label: &str, detail: &str| {
        failed |= ok == Some(false);
        let mark = match ok {
            Some(true) => "✓",
            Some(false) => "✗",
            None => "!",
        };
        println!("  {mark} {label:<16} {}", util::clean(detail));
    };
    let os = if cfg!(target_os = "macos") { "darwin" } else { std::env::consts::OS };
    println!("Freehand {RUST_VERSION} doctor ({os}, Rust)");
    if let Some(git) = util::which("git") {
        match process::capture(Command::new(git).arg("--version"), &[], Duration::from_secs(5), 256) {
            Ok(output) if output.status.success() => {
                row(Some(true), "git", String::from_utf8_lossy(&output.stdout).trim())
            }
            _ => row(None, "git", "could not read the version"),
        }
    } else {
        row(None, "git", "not found (/undo snapshots disabled)");
    }
    let shell = util::which("bash").or_else(|| util::which("sh"));
    row(
        Some(shell.is_some()),
        "shell",
        shell.as_ref().and_then(|p| p.to_str()).unwrap_or("neither bash nor sh found on PATH"),
    );
    let cwd = std::env::current_dir().unwrap_or_default();
    let ok = session::credentials_problem(&session::new_config(&cwd, true, &Map::new())).is_none();
    row(
        Some(ok),
        "credentials",
        if ok { "configured" } else { "not configured — run `freehand login` or set an API key" },
    );
    let home = auth::home();
    for name in ["auth.json", "web.json"] {
        let path = home.join(name);
        if let Ok(m) = path.metadata() {
            let mode = m.permissions().mode() & 0o7777;
            let private = mode & 0o077 == 0;
            let detail =
                if private { String::new() } else { format!(" (too open; run `chmod 600 {}`)", path.display()) };
            row(Some(private), name, &format!("mode {mode:#o}{detail}"));
        }
    }
    let env = |k| std::env::var(k).ok().filter(|s| !s.is_empty());
    let proxies = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"]
        .into_iter()
        .filter_map(|k| env(k).map(|v| format!("{k}={}", proxy(&v))))
        .collect::<Vec<_>>()
        .join(", ");
    row(Some(true), "proxy", if proxies.is_empty() { "none" } else { &proxies });
    let editor = env("VISUAL").or_else(|| env("EDITOR")).unwrap_or_else(|| "unset".into());
    let clip = if cfg!(target_os = "macos") {
        "osascript".into()
    } else {
        util::which("wl-paste").or_else(|| util::which("xclip")).unwrap_or_else(|| "none".into())
    };
    let node = if util::which("node").is_some() { "yes" } else { "no" };
    row(Some(true), "tools", &format!("editor={editor}, clipboard={}, node={node}", clip.display()));
    let mut total: u64 = 0;
    let mut parts = vec![];
    for name in ["sessions", "trace", "snapshots", "trash", "web.log"] {
        let bytes = util::inventory(&home.join(name), usize::MAX).0;
        if bytes != 0 {
            total = total.saturating_add(bytes);
            parts.push(format!("{name} {}", size(bytes)));
        }
    }
    let mut disk =
        if parts.is_empty() { "0 B (empty)".into() } else { format!("{} ({})", size(total), parts.join(", ")) };
    if total > 1_000_000_000 {
        disk.push_str(" — run `freehand gc`");
    }
    row((total <= 1_000_000_000).then_some(true), "disk", &disk);
    i32::from(failed)
}

fn directory(p: &Path) -> bool {
    p.symlink_metadata().is_ok_and(|m| m.is_dir())
}

fn entries(p: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !directory(p) {
        return Ok(Vec::new());
    }
    let mut found = fs::read_dir(p)?.map(|v| v.map(|e| e.path())).collect::<std::io::Result<Vec<_>>>()?;
    found.sort();
    Ok(found)
}

fn modified(p: &Path) -> Option<f64> {
    let m = p.symlink_metadata().ok()?;
    let dt = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    Some(dt.as_secs_f64())
}

struct Sweep {
    dry: bool,
    freed: u64,
    removed: usize,
    /// Lines about snapshot stores, whose size is only known once Git has packed them.
    notes: usize,
}

impl Sweep {
    fn remove(&mut self, path: &Path, label: &str) -> std::io::Result<()> {
        let bytes = util::inventory(path, usize::MAX).0;
        if !self.dry {
            if directory(path) {
                fs::remove_dir_all(path)?;
            } else {
                fs::remove_file(path)?;
            }
        }
        self.freed = self.freed.saturating_add(bytes);
        self.removed += 1;
        let verb = if self.dry { "would remove" } else { "removed" };
        println!("  {verb} {} ({})", util::clean(label), size(bytes));
        Ok(())
    }

    fn collect(&mut self, home: &Path, cutoff: f64) -> std::io::Result<()> {
        let sessions = home.join("sessions");
        let trash = home.join("trash");
        let mut known = HashSet::new();
        let name = |p: &Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
        for entry in entries(&trash)? {
            let id = name(&entry);
            let when = directory(&entry)
                .then(|| modified(&entry.join(session::TRASHED_AT)))
                .flatten()
                .or_else(|| modified(&entry));
            if when.is_some_and(|t| t < cutoff) {
                self.remove(&entry, &format!("trash/{id}"))?;
            } else {
                if let Some((head, tail)) = id.rsplit_once('-') {
                    if !head.is_empty() && tail.len() == 10 && tail.bytes().all(|b| b.is_ascii_digit()) {
                        known.insert(head.into());
                    }
                }
                known.insert(id);
            }
        }
        let live = entries(&sessions)?;
        // If a whole collection is linked or unreadable, its absence cannot prove a trace is orphaned.
        if !sessions.is_symlink() && !trash.is_symlink() {
            known.extend(live.iter().map(|p| name(p)));
            for path in entries(&home.join("trace"))? {
                let id = name(&path);
                if directory(&path) && !known.contains(&id) && !sessions.join(&id).try_exists()? {
                    self.remove(&path, &format!("trace/{id} (orphaned)"))?;
                }
            }
        }
        for dir in live {
            if !directory(&dir) || !directory(&dir.join("log")) || dir.join(".state").is_symlink() {
                continue;
            }
            let output = dir.join("log/outputs");
            let when = modified(&dir.join(".state/meta.json")).or_else(|| modified(&dir));
            let empty_output = fs::read_dir(&output).map_or(true, |mut rd| rd.next().is_none());
            if !when.is_some_and(|t| t < cutoff) || empty_output {
                continue;
            }
            let lock = dir.join(".state/session.lock");
            if lock.is_symlink() {
                continue;
            }
            let _guard = if lock.exists() {
                let Some(held) = util::FileLock::try_exclusive(&lock)? else { continue };
                Some(held)
            } else {
                None
            };
            self.remove(&output, &format!("sessions/{}/log/outputs", name(&dir)))?;
        }
        let has_git = util::which("git").is_some();
        for repo in entries(&home.join("snapshots"))? {
            if !directory(&repo) {
                continue;
            }
            let lock = repo.join("freehand.lock");
            if lock.is_symlink() {
                continue;
            }
            let guard = if lock.exists() {
                let Some(held) = util::FileLock::try_exclusive(&lock)? else { continue };
                Some(held)
            } else {
                None
            };
            let work = repo.join("workdir");
            if work.is_file() && !work.is_symlink() {
                let target = fs::read_to_string(&work).unwrap_or_default();
                let target = Path::new(target.trim());
                let looked_for = target.is_absolute() && !on_removable(target);
                if looked_for && !target.try_exists()? && modified(&repo).is_some_and(|t| t < cutoff) {
                    self.remove(&repo, &format!("snapshots/{} (missing workdir)", name(&repo)))?;
                    continue;
                }
            }
            drop(guard);
            if has_git && repo.join("HEAD").is_file() {
                // After the trash: a session that has just gone no longer needs its files.
                let dry = self.dry;
                for line in snapshots::maintain(&repo, dry, util::now(), &mut |path, label| self.remove(path, label)) {
                    println!("  {}", util::clean(&line));
                    self.notes += 1;
                }
            }
        }
        for log in entries(home)? {
            if name(&log).starts_with("web.log.") && !directory(&log) {
                self.remove(&log, &name(&log))?;
            }
        }
        Ok(())
    }
}

/// Whether a folder is where disks and network shares appear. One that is missing there may only be unplugged.
fn on_removable(folder: &Path) -> bool {
    ["/Volumes", "/media", "/mnt", "/run/media", "/net", "/Network"].iter().any(|mounts| folder.starts_with(mounts))
}

pub(super) fn gc(days: f64, dry: bool) -> i32 {
    let mut sweep = Sweep { dry, freed: 0, removed: 0, notes: 0 };
    if let Err(e) = sweep.collect(&auth::home(), util::now() - days.max(0.) * 86400.) {
        eprintln!("Could not finish cleanup: {e}");
        return 1;
    }
    if sweep.removed == 0 && sweep.notes > 0 {
        return 0;
    }
    if sweep.removed == 0 {
        println!("Nothing to clean (threshold: {days} days).");
    } else {
        println!("{} {}.", if dry { "Would free" } else { "Freed" }, size(sweep.freed));
    }
    0
}

pub(super) fn update(check: bool, all: bool) -> i32 {
    let exe = std::env::current_exe().unwrap_or_default();
    #[cfg(target_os = "macos")]
    if let Some(result) = super::mac_update::run(&exe, check, all) {
        return result;
    }
    if all {
        eprintln!("--all requires the local build in ~/Applications/FreehandR.app.");
        return 2;
    }
    let source = Path::new(env!("CARGO_MANIFEST_DIR"));
    if exe.starts_with(source.join("target")) && source.join("Cargo.toml").is_file() {
        println!(
            "Freehand {RUST_VERSION} runs from a source checkout at {}. Update it with git pull and rebuild.",
            source.display()
        );
        return 0;
    }
    if exe.ancestors().any(|p| p.ends_with("FreehandR.app")) {
        if let Some(brew) = util::which("brew") {
            let args = ["list", "--cask", "--versions", "freehand-rust"];
            let owned = process::capture(Command::new(&brew).args(args), &[], Duration::from_secs(30), 4096)
                .is_ok_and(|out| out.status.success() && out.stdout.starts_with(b"freehand-rust "));
            if owned {
                let action = if check { "outdated" } else { "upgrade" };
                println!("Freehand {RUST_VERSION}: brew {action} --cask freehand-rust");
                return Command::new(brew)
                    .args([action, "--cask", "freehand-rust"])
                    .status()
                    .ok()
                    .and_then(|s| s.code())
                    .unwrap_or(1);
            }
        }
    }
    let repo = option_env!("FH_RELEASE_REPO").unwrap_or("Xanawer/FreehandR");
    println!(
        "Freehand {RUST_VERSION} (Rust). Download the latest build from https://github.com/{repo}/releases/latest"
    );
    0
}
