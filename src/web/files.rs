//! Files named in a reply have to stay under the actual session's roots. Always check the resolved path
//! and content type. No document or model-written HTML is served as active content on the app origin.
pub(super) mod documents;
use super::{live::Conversation, sidebar, Error, Reply, Result};
use crate::{
    control::{Images, IMAGES_MAX},
    runtime::images::image_mime,
    session, util,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::Value;
use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// For one image of a message, and for file previews.
pub(super) const IMAGE_MAX: usize = 4_000_000;

pub(super) fn encoded(s: &str) -> String {
    let mut value = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            value.push(b as char)
        } else {
            value.push_str(&format!("%{b:02X}"))
        }
    }
    value
}

pub(super) fn export(c: &Conversation, md: bool) -> Reply {
    let title = session::info(&c.dir).map(|i| i.title).unwrap_or_default();
    let mut name = String::new();
    let mut space = false;
    for ch in title.chars().filter(|&ch| ch >= ' ' && !"\\/:*?\"<>|".contains(ch)) {
        if ch.is_whitespace() || ch == '.' {
            space = true;
            continue;
        }
        if space {
            name.push('-');
            space = false
        }
        name.push(ch);
    }
    let name = util::clip(name.trim_matches(['-', '_']), 80);
    let id = c.dir.file_name().unwrap().to_string_lossy();
    let plain = name.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect::<String>();
    let plain = plain.trim_matches(['-', '_']);
    let plain = if plain.is_empty() { &id } else { plain };
    let name: &str = if name.is_empty() { &id } else { &name };
    let (ext, kind, body) = if md {
        ("md", "text/markdown; charset=utf-8", session::export_markdown(&c.dir, 60))
    } else {
        ("html", "text/html; charset=utf-8", crate::export::export_html(&c.dir))
    };
    let disposition =
        format!("attachment; filename=\"freehand-{plain}.{ext}\"; filename*=UTF-8''freehand-{}.{ext}", encoded(name));
    Reply::data(kind, body.into_bytes())
        .header("Content-Disposition", disposition)
        .header("Content-Security-Policy", "sandbox")
}

pub(super) fn read(path: &Path, limit: u64, msg: &str) -> Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| Error::new(404, "This file could not be found or read."))?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::missing());
    }
    if meta.len() > limit {
        return Err(Error::new(413, msg));
    }
    let mut data = Vec::with_capacity(meta.len() as usize);
    file.take(limit + 1).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(Error::new(413, msg));
    }
    Ok(data)
}

fn saved(c: &Conversation, name: &str, queued: bool) -> Result<Vec<u8>> {
    let Some((n, ext)) = name.split_once('.') else { return Err(Error::missing()) };
    if !matches!(ext, "png" | "jpg" | "gif" | "webp") || n.len() != 4 || !n.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::missing());
    }
    let mut folder = c.dir.clone();
    if queued {
        folder.push(".state/queue");
        if folder.is_symlink() {
            return Err(Error::missing());
        }
    }
    folder.push("images");
    if folder.is_symlink() {
        return Err(Error::missing());
    }
    read(&folder.join(name), 20_000_000, "The image is too large to show.")
}

fn image_reply(bytes: Vec<u8>) -> Result<Reply> {
    let kind = image_mime(&bytes);
    if kind.is_empty() {
        return Err(Error::new(404, "That is not an image."));
    }
    Ok(Reply::data(kind, bytes))
}

pub(super) fn picture(c: &Conversation, name: &str, queued: bool) -> Result<Reply> {
    Ok(image_reply(saved(c, name, queued)?)?.header("Cache-Control", "private, max-age=86400"))
}

pub(super) fn attached(c: &Conversation, data: &Value) -> Result<Images> {
    let mut out = vec![];
    for img in data["images"].as_array().into_iter().flatten().take(IMAGES_MAX) {
        let invalid = || Error::bad("An image could not be read.");
        let raw = STANDARD.decode(img["data"].as_str().ok_or_else(invalid)?).map_err(|_| invalid())?;
        let name = img["name"].as_str().filter(|v| !v.is_empty()).unwrap_or("image");
        if raw.len() > IMAGE_MAX {
            return Err(Error::new(413, &format!("{name} is larger than 4 MB.")));
        }
        if image_mime(&raw).is_empty() {
            return Err(invalid());
        }
        out.push((name.into(), raw));
    }
    for img in data["pictures"].as_array().into_iter().flatten().take(IMAGES_MAX - out.len()) {
        let name = img.as_str().ok_or_else(Error::missing)?;
        let raw = saved(c, name, false)?;
        if image_mime(&raw).is_empty() {
            return Err(Error::new(404, "An image of that message is no longer there."));
        }
        out.push((name.into(), raw))
    }
    Ok(out)
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = std::process::Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(cwd).args(["-c", "core.fsmonitor=false"]).args(args);
    let r = crate::process::capture(&mut cmd, &[], std::time::Duration::from_secs(2), 1_000_000).ok()?;
    if !r.status.success() {
        return None;
    }
    String::from_utf8(r.stdout).ok()
}

fn identity(cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    let text = git(cwd, &["rev-parse", "--show-toplevel", "--git-common-dir"])?;
    let lines = text.lines().collect::<Vec<_>>();
    if lines.len() != 2 || lines.iter().any(|l| l.is_empty()) {
        return None;
    }
    Some((cwd.join(lines[0]).canonicalize().ok()?, cwd.join(lines[1]).canonicalize().ok()?))
}

fn related(cwd: &Path, path: &Path) -> Option<bool> {
    let listing = git(cwd, &["worktree", "list", "--porcelain", "-z"])?;
    let blocks = listing.strip_suffix("\0\0")?.split("\0\0");
    for block in blocks {
        let fields = block.split('\0').collect::<Vec<_>>();
        if fields.iter().any(|f| *f == "bare" || f.starts_with("prunable")) {
            continue;
        }
        let Some(raw) = fields.iter().find_map(|f| f.strip_prefix("worktree ")) else { continue };
        let Ok(root) = Path::new(raw).canonicalize() else { continue };
        if !path.starts_with(&root) {
            continue;
        }
        let (main, store) = identity(cwd)?;
        if main != root {
            return Some(identity(&root)? == (root, store));
        }
    }
    Some(false)
}

fn resolve(c: &Conversation, raw: &str) -> Result<PathBuf> {
    scoped(&c.workdir(), &c.dir, raw)
}

fn scoped(work: &Path, dir: &Path, raw: &str) -> Result<PathBuf> {
    let work = work.canonicalize().map_err(|_| Error::missing())?;
    let path = work.join(sidebar::expand(raw)).canonicalize().map_err(|_| Error::missing())?;
    let allowed = [work.clone(), dir.to_owned(), std::env::temp_dir(), PathBuf::from("/tmp")]
        .into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .any(|p| path.starts_with(p));
    if !path.is_file() || !allowed && !related(&work, &path).unwrap_or(false) {
        return Err(Error::new(
            404,
            "This file is outside the session's working directory, its Git worktrees, \
            and the session or temporary directories.",
        ));
    }
    Ok(path)
}

#[cfg(feature = "gui")]
pub(crate) fn local_image(work: &Path, dir: &Path, raw: &str) -> Option<Vec<u8>> {
    let raw = documents::local_path(raw).ok()?;
    let path = scoped(work, dir, &raw).ok()?;
    let bytes = read(&path, 20_000_000, "The image is too large to show.").ok()?;
    (!image_mime(&bytes).is_empty()).then_some(bytes)
}

/// An image a reply shows. With the turn that wrote it, the first one read is kept: a later chart can use the same
/// temporary file name, and the file can go away.
pub(super) fn image(c: &Conversation, raw: &str, turn: &str) -> Result<Reply> {
    const LIMIT: (u64, &str) = (20_000_000, "The image is too large to show.");
    let named = (1..=16).contains(&turn.len()) && turn.bytes().all(|b| b.is_ascii_digit());
    // With the blobs a branch copies, never among the numbered attachments.
    let folder = c.dir.join(crate::runtime::imagefiles::DIRECTORY);
    let saved = folder.join(format!("reply-{turn}-{}", util::sha_hex(raw.as_bytes())));
    if named && !folder.is_symlink() {
        // A damaged copy can be replaced while the original is still there.
        if let Ok(reply) = read(&saved, LIMIT.0, LIMIT.1).and_then(image_reply) {
            return Ok(reply);
        }
    }
    let bytes = read(&resolve(c, raw.strip_prefix("file://").unwrap_or(raw))?, LIMIT.0, LIMIT.1)?;
    if named && !image_mime(&bytes).is_empty() {
        // A session that cannot be written to still shows the original.
        let _ = keep(&folder, &saved, &bytes);
    }
    image_reply(bytes)
}

fn keep(folder: &Path, saved: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let _ = fs::DirBuilder::new().mode(0o700).create(folder);
    if folder.is_symlink() {
        return Ok(());
    }
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    std::io::Write::write_all(&mut file, bytes)?;
    file.persist(saved)?;
    Ok(())
}
