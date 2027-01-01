//! Images and long pastes stay collapsed while editing. Only the text and image parts go into the request.
use crate::process::capture;
use crate::runtime::images::image_mime;
use crate::util::home_dir;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

static IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)'([^']+?\.(?:png|jpe?g|gif|webp))'|"([^"]+?\.(?:png|jpe?g|gif|webp))"|"#,
        r#"((?:[^\s'"\\]|[\u00a0\u202f]|\\.)+\.(?:png|jpe?g|gif|webp))"#
    ))
    .unwrap()
});
static EXT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\.(?:png|jpe?g|gif|webp)$").unwrap());
static WINDOWS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[a-zA-Z]:[\\/]|\\\\)").unwrap());
static ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\(.)").unwrap());
static CLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([ \u202f])([AP]M\.\w+)$").unwrap());
static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[Pasted text #(\d+) \+\d+ lines\]|\[Image #(\d+)\]").unwrap());

pub fn span(text: &str, mut edit: Range<usize>) -> Range<usize> {
    // Tokens are at most ~40 bytes wide; slice the local window first so per-keystroke checks stay O(1).
    let mut win_start = edit.start.saturating_sub(64);
    while win_start > 0 && !text.is_char_boundary(win_start) {
        win_start -= 1;
    }
    let mut win_end = edit.end.saturating_add(64).min(text.len());
    while win_end < text.len() && !text.is_char_boundary(win_end) {
        win_end += 1;
    }
    let window = &text[win_start..win_end];
    if !window.as_bytes().contains(&b'[') {
        return edit;
    }
    if window.contains("[Pasted text #") || window.contains("[Image #") {
        for t in TOKEN.find_iter(window) {
            let ts = win_start + t.start();
            let te = win_start + t.end();
            if edit.is_empty() && ts < edit.start && edit.start < te {
                return te..te;
            }
            if edit.start < te && edit.end > ts {
                edit = edit.start.min(ts)..edit.end.max(te);
            }
        }
    }
    edit
}

pub fn image_limit(cfg: &Map<String, Value>) -> usize {
    cfg.get("image_max_bytes").and_then(Value::as_u64).filter(|n| *n != 0).unwrap_or(4_000_000) as usize
}

pub fn size_text(bytes: usize) -> String {
    match bytes {
        ..1024 => format!("{bytes} bytes"),
        1024..1048576 => format!("{} KB", bytes / 1024),
        _ => format!("{:.1} MB", bytes as f64 / 1048576.),
    }
}

fn existing(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let path = raw.strip_prefix("~/").map_or_else(|| cwd.join(raw), |rel| home_dir().join(rel));
    if path.is_file() {
        return Some(path);
    }
    let path = path.to_str()?;
    let m = CLOCK.captures(path)?;
    let space = if &m[1] == " " { "\u{202f}" } else { " " };
    let other = PathBuf::from(format!("{}{}{}", &path[..m.get(1)?.start()], space, &m[2]));
    other.is_file().then_some(other)
}

fn resolve(raw: &str, cwd: &Path, escaped: bool) -> Option<PathBuf> {
    if let Some(path) = existing(raw, cwd) {
        return Some(path);
    }
    if WINDOWS.is_match(raw) {
        if cfg!(target_os = "linux") {
            let cmd = &mut Command::new("wslpath");
            let out = capture(cmd.args(["-a", "-u", raw]), &[], Duration::from_secs(2), 32768).ok()?;
            let translated = std::str::from_utf8(&out.stdout).ok()?.trim_end_matches(['\n', '\r']);
            if out.status.success() && Path::new(translated).is_absolute() {
                return existing(translated, cwd);
            }
        }
        return None;
    }
    if escaped && raw.contains('\\') {
        return existing(&ESCAPE.replace_all(raw, "$1"), cwd);
    }
    None
}

fn image_path(text: &str, cwd: &Path) -> Option<PathBuf> {
    let raw = text.trim();
    if raw.len() > 4096 {
        return None;
    }
    let quoted = raw.len() > 1 && raw.starts_with(['\'', '"']) && raw.as_bytes().first() == raw.as_bytes().last();
    let raw = if quoted { &raw[1..raw.len() - 1] } else { raw };
    if raw.contains('\n') || !EXT.is_match(raw) {
        return None;
    }
    resolve(raw, cwd, !quoted)
}

pub(crate) fn bounded_read(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let f = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut data = vec![];
    f.take(limit.saturating_add(1) as u64).read_to_end(&mut data)?;
    Ok(data)
}

pub type NamedImage = (PathBuf, Vec<u8>);
pub fn find_images(text: &str, cwd: &Path, limit: usize) -> (Vec<NamedImage>, Vec<String>) {
    let (mut found, mut problems, mut seen) = (vec![], vec![], HashSet::new());
    for m in IMAGE.captures_iter(text) {
        let escaped = m.get(3).is_some();
        let Some(raw) = m.get(1).or(m.get(2)).or(m.get(3)) else { continue };
        if escaped && text[raw.end()..].chars().next().is_some_and(|c| !c.is_whitespace() && !",.;:)!?".contains(c)) {
            continue;
        }
        let Some(path) = resolve(raw.as_str(), cwd, escaped) else { continue };
        if !seen.insert(path.clone()) {
            continue;
        }
        let problem = match bounded_read(&path, limit) {
            Ok(data) if data.len() > limit => "too large".to_string(),
            Ok(data) if image_mime(&data).is_empty() => "not a valid image".to_string(),
            Ok(data) => {
                found.push((path, data));
                continue;
            }
            Err(e) => e.to_string(),
        };
        problems.push(format!("{} was not attached ({problem})", path.display()));
    }
    (found, problems)
}

pub fn store_image(dir: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let folder = dir.join("images");
    fs::create_dir_all(&folder)?;
    let ext = match image_mime(bytes) {
        "image/png" => "png",
        "image/gif" => "gif",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        _ => "bin",
    };
    let mut n = folder
        .read_dir()?
        .flatten()
        .filter_map(|e| e.path().file_stem()?.to_str()?.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    loop {
        n = n.checked_add(1).ok_or_else(|| io::Error::other("no more image numbers"))?;
        let path = folder.join(format!("{n:04}.{ext}"));
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(mut f) => {
                f.write_all(bytes)?;
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

#[derive(Default)]
pub struct Message {
    pub visible: String,
    pub text: String,
    pub labels: Vec<String>,
    pub images: Vec<Arc<[u8]>>,
    pub problems: Vec<String>,
}

impl Message {
    pub fn plain(text: &str) -> Self {
        Self { visible: text.to_owned(), text: text.to_owned(), ..Default::default() }
    }
}

struct Attachment {
    label: String,
    data: Arc<[u8]>,
    path: Option<PathBuf>,
}

#[derive(Default)]
pub struct Drafts {
    images: Vec<Attachment>,
    pastes: Vec<(String, String)>,
}

fn index(capture: Option<regex::Match<'_>>) -> Option<usize> {
    capture?.as_str().parse::<usize>().ok()?.checked_sub(1)
}

fn shell_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b)) {
        return s.into_owned();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

impl Drafts {
    fn add(&mut self, data: Vec<u8>, path: Option<PathBuf>, limit: usize) -> Result<String, String> {
        let label = path
            .as_deref()
            .and_then(Path::file_name)
            .map_or_else(|| "clipboard".into(), |name| name.to_string_lossy().into_owned());
        if image_mime(&data).is_empty() {
            return Err(format!("{label} is not a png, jpeg, gif or webp image"));
        }
        if data.len() > limit {
            let size = path.as_ref().and_then(|p| p.metadata().ok()).map_or(data.len(), |m| m.len() as usize);
            return Err(format!("{label} is {}, above the {} limit", size_text(size), size_text(limit)));
        }
        self.images.push(Attachment { label, data: data.into(), path });
        Ok(format!("[Image #{}] ", self.images.len()))
    }

    pub fn clipboard(&mut self, limit: usize, pasted: bool) -> Result<String, String> {
        match clipboard_image(limit) {
            Ok(Some(data)) => self.add(data, None, limit),
            Ok(None) if pasted => Err("Nothing to paste: no text or image on the clipboard".into()),
            Ok(None) if cfg!(target_os = "macos") => Err("No image on the clipboard (Cmd+V pastes text)".into()),
            Ok(None) => Err("No image on the clipboard".into()),
            Err(e) if pasted => {
                Err(format!("Nothing to paste: no text on the clipboard, and no image could be read ({e})"))
            }
            Err(e) => Err(format!("Could not read the clipboard ({e})")),
        }
    }

    pub fn paste(&mut self, data: &str, cwd: &Path, limit: usize) -> Result<String, String> {
        if data.is_empty() {
            return self.clipboard(limit, true);
        }
        if let Some(path) = image_path(data, cwd) {
            let bytes = bounded_read(&path, limit).map_err(|e| e.to_string())?;
            return self.add(bytes, Some(path), limit);
        }
        let lines = data.trim_end_matches('\n').bytes().filter(|c| *c == b'\n').count() + 1;
        if data.chars().count() > 1500 || lines > 20 {
            let token = format!("[Pasted text #{} +{lines} lines]", self.pastes.len() + 1);
            self.pastes.push((token.clone(), data.into()));
            return Ok(token + " ");
        }
        Ok(data.to_owned())
    }

    pub fn expand(&self, text: &str) -> String {
        TOKEN
            .replace_all(text, |c: &regex::Captures<'_>| {
                index(c.get(1))
                    .and_then(|i| self.pastes.get(i))
                    .filter(|(t, _)| t == &c[0])
                    .map_or_else(|| c[0].to_owned(), |(_, b)| b.clone())
            })
            .into_owned()
    }

    pub fn for_history(&self, text: &str) -> String {
        let expanded = self.expand(text);
        let (mut result, mut at) = (String::new(), 0);
        for c in TOKEN.captures_iter(&expanded) {
            let Some(image) = index(c.get(2)).and_then(|n| self.images.get(n)) else { continue };
            let token = c.get(0).unwrap();
            result.push_str(&expanded[at..token.start()]);
            at = token.end();
            if let Some(p) = &image.path {
                result.push_str(&shell_path(p));
            } else if expanded[at..].starts_with(' ') {
                at += 1;
            }
        }
        result.push_str(&expanded[at..]);
        result
    }

    pub fn compose(&self, visible: &str, body: &str, cwd: &Path, limit: usize) -> Message {
        let text = self.expand(body);
        let mut message = Message { visible: visible.to_owned(), text, ..Default::default() };
        let mut seen = HashSet::new();
        for c in TOKEN.captures_iter(&message.text) {
            let Some(n) = index(c.get(2)) else { continue };
            let Some(a) = self.images.get(n) else { continue };
            if seen.insert(n) {
                message.images.push(a.data.clone());
                message.labels.push(format!("{} {} · {}", &c[0], a.label, size_text(a.data.len())));
            }
        }
        let (found, problems) = find_images(&message.text, cwd, limit);
        for (path, data) in found {
            let path = path.strip_prefix(home_dir()).map_or_else(|_| path.clone(), |rel| Path::new("~").join(rel));
            message.labels.push(format!("{} · {}", path.display(), size_text(data.len())));
            message.images.push(data.into());
        }
        message.problems = problems;
        message
    }
}

#[cfg(target_os = "macos")]
fn clipboard_image(limit: usize) -> io::Result<Option<Vec<u8>>> {
    let d = tempfile::tempdir()?;
    let png = d.path().join("clip.png");
    for (kind, name) in [("PNGf", "clip.png"), ("TIFF", "clip.tiff")] {
        let path = d.path().join(name);
        let script = format!(
            "on run argv\nset f to (open for access POSIX file (item 1 of argv) \
            with write permission)\ntry\nwrite (the clipboard as «class {kind}») to f\n\
            end try\nclose access f\nend run"
        );
        let cmd = &mut Command::new("osascript");
        let read = capture(cmd.arg("-e").arg(script).arg(&path), &[], Duration::from_secs(5), 512)?;
        if !read.status.success() {
            return Err(io::Error::other("osascript did not answer"));
        }
        if path.metadata().is_ok_and(|m| m.len() > 0) {
            if kind == "TIFF" {
                let mut cmd = Command::new("sips");
                cmd.args(["-s", "format", "png"]).arg(path).arg("--out").arg(&png);
                if !capture(&mut cmd, &[], Duration::from_secs(10), 512)?.status.success() {
                    return Err(io::Error::other("sips could not convert the image"));
                }
            }
            return bounded_read(&png, limit).map(Some);
        }
    }
    Ok(None)
}

#[cfg(not(target_os = "macos"))]
fn clipboard_image(limit: usize) -> io::Result<Option<Vec<u8>>> {
    let get = |tool, args: &[&str], size| -> io::Result<Option<Vec<u8>>> {
        let result = capture(Command::new(tool).args(args), &[], Duration::from_secs(5), size)?;
        Ok((result.status.success() && !result.stdout.is_empty()).then_some(result.stdout))
    };
    let png = |types: Vec<u8>| String::from_utf8_lossy(&types).split_whitespace().any(|s| s == "image/png");
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && crate::util::which("wl-paste").is_some() {
        if get("wl-paste", &["--list-types"], 65536)?.is_some_and(png) {
            return get("wl-paste", &["--type", "image/png"], limit.saturating_add(1));
        }
        return Ok(None);
    }
    if crate::util::which("xclip").is_none() {
        return Err(io::Error::other("install wl-clipboard (Wayland) or xclip (X11)"));
    }
    let xclip = |t, size| get("xclip", &["-selection", "clipboard", "-t", t, "-o"], size);
    if xclip("TARGETS", 65536)?.is_some_and(png) {
        return xclip("image/png", limit.saturating_add(1));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\ncontent";

    #[test]
    fn typed_quoted_dragged_and_literal_paths_attach_existing_images_only_once() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        for name in ["snap.png", "name a.PNG", "shot 1\u{202f}AM.png", "name\\ z.png", "name z.png", "x.webp"] {
            fs::write(cwd.join(name), PNG).unwrap();
        }
        let body = "see 'name a.PNG' snap.png, \"shot 1 AM.png\" snap.png name\\ z.png x.webpx gone.png";
        let (images, notes) = find_images(body, cwd, 100);
        assert!(notes.is_empty());
        let names: Vec<_> = images.iter().map(|(path, _)| path.file_name().unwrap().to_str().unwrap()).collect();
        assert_eq!(names, ["name a.PNG", "snap.png", "shot 1\u{202f}AM.png", "name\\ z.png"]);
        assert_eq!(find_images("shot\\ 1\u{202f}AM.png.", cwd, 100).0.len(), 1);
        assert_eq!(find_images("name\\ a.PNG!", cwd, 100).0.len(), 1);
        assert!(find_images(&format!("{} {}", cwd.join("snap.png").display(), "./snap.png"), cwd, 100).0.len() == 1);
    }

    #[test]
    fn images_require_matching_bytes_and_respect_size_limit_and_order() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        fs::write(cwd.join("too.jpg"), PNG).unwrap();
        fs::write(cwd.join("bad.jpeg"), "html").unwrap();
        fs::write(cwd.join("ok.gif"), "GIF89a").unwrap();
        let (images, notes) = find_images("bad.jpeg, too.jpg ok.gif", cwd, 10);
        assert_eq!(images.len(), 1);
        assert!(notes[0].ends_with("bad.jpeg was not attached (not a valid image)"));
        assert!(notes[1].ends_with("too.jpg was not attached (too large)"));
        let path = store_image(cwd, PNG).unwrap();
        assert!(path.ends_with("0001.png"));
        fs::write(cwd.join("images/0004.jpg"), "old").unwrap();
        assert!(store_image(cwd, b"GIF89a").unwrap().ends_with("0005.gif"));
        assert_eq!(fs::read(path).unwrap(), PNG);
        assert_eq!(size_text(1023), "1023 bytes");
        assert_eq!(size_text(1035), "1 KB");
        assert_eq!(size_text(1048576), "1.0 MB");
    }

    #[test]
    fn history_only_replaces_image_labels_that_refer_to_attachments() {
        let mut drafts = Drafts::default();
        let text = "record [Image #12] under notes";
        assert_eq!(drafts.for_history(text), text);
        let path = Path::new("local shot.png");
        drafts.add(PNG.to_vec(), Some(path.into()), 99).unwrap();
        drafts.add(PNG.to_vec(), None, 99).unwrap();
        let mixed = "look [Image #1] [Image #2] and [Image #12] here";
        assert_eq!(drafts.for_history(mixed), format!("look {} and [Image #12] here", shell_path(path)));
    }

    #[test]
    fn paste_thresholds_count_characters_and_history_never_needs_clipboard_data() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        let mut drafts = Drafts::default();
        let short = "界".repeat(1500);
        assert_eq!(drafts.paste(&short, cwd, 99).unwrap(), short);
        let body = "many\n".repeat(21);
        let paste = drafts.paste(&body, cwd, 99).unwrap();
        assert_eq!(paste, "[Pasted text #1 +21 lines] ");
        let first = drafts.add(PNG.to_vec(), None, 99).unwrap();
        fs::write(cwd.join("local shot.png"), PNG).unwrap();
        let second = drafts.paste("'local shot.png' ", cwd, 99).unwrap();
        let input = format!("{second}{paste}{first}{second}end");
        let msg = drafts.compose(&input, &input, cwd, 99);
        assert_eq!(msg.images.len(), 2);
        assert_eq!(msg.labels, ["[Image #2] local shot.png · 15 bytes", "[Image #1] clipboard · 15 bytes"]);
        assert_eq!(msg.text, format!("{second}{body} {first}{second}end"));
        let path = shell_path(&cwd.join("local shot.png"));
        assert_eq!(drafts.for_history(&input), format!("{path} {body} {path} end"));
        assert!(drafts.add(PNG.into(), None, 1).unwrap_err().contains("above"));
        assert!(drafts.add(vec![], None, 99).unwrap_err().contains("not a png"));
    }

    #[test]
    fn span_window_and_oversized_image_path_stay_bounded() {
        let d = tempfile::tempdir().unwrap();
        let prefix = "x ".repeat(10_000);
        let token = "[Image #12]";
        let text = format!("{prefix}{token} tail");
        let start = prefix.len();
        assert_eq!(span(&text, start + 3..start + 4), start..start + token.len());
        assert_eq!(
            span(&text, start + token.len() + 2..start + token.len() + 3),
            start + token.len() + 2..start + token.len() + 3
        );
        let huge = format!("{}.png", "a".repeat(5000));
        assert!(image_path(&huge, d.path()).is_none());
    }
}
