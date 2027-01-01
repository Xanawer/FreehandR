//! Small helpers shared by the runtime and the interface: hashes, atomic JSON files, advisory locks, time.

use crate::pyjson;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IoSlice, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub type Obj = Map<String, Value>;

/// Inode + nanosecond timestamps identifying one immutable file version.
/// Returns `None` on coarse-timestamp filesystems (`nsec == 0`) so callers bypass caching safely.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileStamp {
    pub(crate) fn of(meta: &fs::Metadata) -> Option<Self> {
        let mtime_nsec = meta.mtime_nsec();
        let ctime_nsec = meta.ctime_nsec();
        if mtime_nsec == 0 && ctime_nsec == 0 {
            return None;
        }
        Some(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec,
            ctime: meta.ctime(),
            ctime_nsec,
        })
    }

    pub(crate) fn path(path: &Path) -> Option<Self> {
        fs::metadata(path).ok().and_then(|m| Self::of(&m))
    }
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Match the byte length of one escape or control sequence starting at `b[i]` (CSI, OSC, charset, or C0/C1 control).
fn escape_len(b: &[u8], i: usize) -> Option<usize> {
    let cur = b[i];
    if cur == 0x1b {
        if i + 1 < b.len() {
            match b[i + 1] {
                b'[' => {
                    if let Some(end) = csi_end(b, i + 2) {
                        return Some(end - i);
                    }
                }
                b']' => {
                    if let Some(end) = osc_end(b, i + 2) {
                        return Some(end - i);
                    }
                }
                b'(' | b')' if i + 2 < b.len() && (b[i + 2].is_ascii_uppercase() || b[i + 2].is_ascii_digit()) => {
                    return Some(3);
                }
                _ => {}
            }
        }
        return Some(1);
    }
    if cur == 0xc2 && i + 1 < b.len() && (0x80..=0x9f).contains(&b[i + 1]) {
        match b[i + 1] {
            0x9b => {
                if let Some(end) = csi_end(b, i + 2) {
                    return Some(end - i);
                }
            }
            0x9d => {
                if let Some(end) = osc_end(b, i + 2) {
                    return Some(end - i);
                }
            }
            _ => {}
        }
        return Some(2);
    }
    if (cur < 0x20 && cur != b'\n' && cur != b'\t') || cur == 0x7f {
        return Some(1);
    }
    None
}

fn csi_end(b: &[u8], mut j: usize) -> Option<usize> {
    while j < b.len() && matches!(b[j], b'0'..=b'9' | b';' | b'?' | b'<' | b'>' | b'=') {
        j += 1;
    }
    while j < b.len() && (0x20..=0x2f).contains(&b[j]) {
        j += 1;
    }
    if j < b.len() && (0x40..=0x7e).contains(&b[j]) {
        Some(j + 1)
    } else {
        None
    }
}

fn osc_end(b: &[u8], mut j: usize) -> Option<usize> {
    while j < b.len() {
        match b[j] {
            0x07 => return Some(j + 1),
            0x1b => return (j + 1 < b.len() && b[j + 1] == b'\\').then_some(j + 2),
            0xc2 if j + 1 < b.len() && b[j + 1] == 0x9c => return Some(j + 2),
            _ => j += 1,
        }
    }
    None
}

/// Zero-copy when clean; strips terminal escapes and control characters otherwise.
pub(crate) fn clean_cow(text: &str) -> Cow<'_, str> {
    let b = text.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        let cur = b[i];
        if (cur >= 0x20 && cur != 0x7f && cur != 0xc2) || cur == b'\n' || cur == b'\t' {
            i += 1;
            continue;
        }
        if let Some(skip) = escape_len(b, i) {
            let mut out = String::with_capacity(text.len().saturating_sub(skip));
            out.push_str(&text[..i]);
            i += skip;
            let mut start = i;
            while i < b.len() {
                let c = b[i];
                if (c >= 0x20 && c != 0x7f && c != 0xc2) || c == b'\n' || c == b'\t' {
                    i += 1;
                    continue;
                }
                if let Some(len) = escape_len(b, i) {
                    if start < i {
                        out.push_str(&text[start..i]);
                    }
                    i += len;
                    start = i;
                } else {
                    i += 1;
                }
            }
            if start < b.len() {
                out.push_str(&text[start..]);
            }
            return Cow::Owned(out);
        }
        i += 1;
    }
    Cow::Borrowed(text)
}

/// Text from the model or a command with terminal control sequences removed: written raw, they act on the terminal
/// (clear the screen, move the cursor, set the clipboard) instead of being read. Newlines and tabs stay.
/// Unlike the Python `clean`, it also removes the 8-bit controls (U+0080 to U+009F), which some terminals act on.
pub fn clean(text: &str) -> String {
    clean_cow(text).into_owned()
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub(crate) fn digest_hex(digest: &[u8]) -> String {
    let mut buf = Vec::with_capacity(digest.len() * 2);
    for &b in digest {
        buf.push(HEX[(b >> 4) as usize]);
        buf.push(HEX[(b & 0x0f) as usize]);
    }
    String::from_utf8(buf).unwrap()
}

pub fn sha_hex(data: &[u8]) -> String {
    digest_hex(&Sha256::digest(data))
}

/// `round(x, n)` as Python does it for the values written to logs (half to even is close enough for display).
pub fn round(x: f64, n: i32) -> f64 {
    let p = 10f64.powi(n);
    (x * p).round() / p
}

/// A JSON number that Python would write as a float (`3.0`), not an int.
pub fn float(x: f64) -> Value {
    serde_json::Number::from_f64(x).map(Value::Number).unwrap_or(Value::Null)
}

pub fn read_json(path: &Path) -> io::Result<Value> {
    let bytes = fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// `read_json(path, default)`: the default only when the file is missing.
pub fn read_json_or(path: &Path, default: Value) -> io::Result<Value> {
    match read_json(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(default),
        other => other,
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{name}.{}.{seq:x}.tmp", std::process::id()))
}

/// Write through a temporary file and rename, so a crash leaves the old file whole. Returns the bytes written.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = tmp_path(path);
    let mut f = match File::create(&tmp) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            File::create(&tmp)?
        }
        Err(e) => return Err(e),
    };
    f.write_all(data)?;
    drop(f);
    fs::rename(&tmp, path)
}

/// `write_json` of the runtime: indent 1, non-ASCII kept, a trailing newline.
pub fn write_json(path: &Path, data: &Value) -> io::Result<Vec<u8>> {
    let raw = pyjson::to_string_with_newline(data, pyjson::FILE).into_bytes();
    write_atomic(path, &raw)?;
    Ok(raw)
}

/// Python's `json.dumps(data, indent=1) + "\n"` (ASCII escapes), as session.json and auth.json are written.
pub fn write_json_ascii(path: &Path, data: &Value) -> io::Result<()> {
    write_atomic(path, pyjson::to_string_with_newline(data, pyjson::FILE_ASCII).as_bytes())
}

pub fn append_line(path: &Path, line: &str) -> io::Result<()> {
    let mut f = match OpenOptions::new().create(true).append(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            OpenOptions::new().create(true).append(true).open(path)?
        }
        Err(e) => return Err(e),
    };
    write_line(&mut f, line)
}

/// Write `line` + `\n` in a single syscall on the common path.
pub(crate) fn write_line(w: &mut impl Write, line: &str) -> io::Result<()> {
    let bytes = line.as_bytes();
    let total = bytes.len() + 1;
    let bufs = [IoSlice::new(bytes), IoSlice::new(b"\n")];
    let n = w.write_vectored(&bufs)?;
    if n == total {
        return Ok(());
    }
    if n < bytes.len() {
        w.write_all(&bytes[n..])?;
    }
    w.write_all(b"\n")
}

/// An advisory `flock` held until dropped.
pub struct FileLock {
    file: File,
}

impl FileLock {
    fn open(path: &Path) -> io::Result<File> {
        match OpenOptions::new().create(true).append(true).read(true).open(path) {
            Ok(f) => Ok(f),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Some(dir) = path.parent() {
                    fs::create_dir_all(dir)?;
                }
                OpenOptions::new().create(true).append(true).read(true).open(path)
            }
            Err(e) => Err(e),
        }
    }

    /// Shared probes from two readers must not mistake each other for an active writer.
    pub(crate) fn held(path: &Path) -> bool {
        let Ok(file) = File::open(path) else { return false };
        file.try_lock_shared().is_err()
    }

    /// The same for whoever must not guess: only a lock that does not exist is surely free without a look.
    pub(crate) fn probe(path: &Path) -> io::Result<bool> {
        let file = match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            file => file?,
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }

    /// Lock an existing directory for short metadata updates. A late background result must never
    /// recreate a session that the person has moved to Trash.
    pub(crate) fn directory(path: &Path) -> io::Result<FileLock> {
        let file = File::open(path)?;
        file.lock()?;
        Ok(FileLock { file })
    }

    /// Wait for the lock.
    pub fn exclusive(path: &Path) -> io::Result<FileLock> {
        let file = Self::open(path)?;
        file.lock()?;
        Ok(FileLock { file })
    }

    /// A lock that others may share, or None while someone holds it alone.
    pub(crate) fn try_shared(path: &Path) -> io::Result<Option<FileLock>> {
        let file = Self::open(path)?;
        match file.try_lock_shared() {
            Ok(()) => Ok(Some(FileLock { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }

    /// The lock now, or None when another process holds it.
    pub fn try_exclusive(path: &Path) -> io::Result<Option<FileLock>> {
        let file = Self::open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(FileLock { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub fn strftime_local(fmt: &str) -> String {
    chrono::Local::now().format(fmt).to_string()
}

pub fn strftime_utc(fmt: &str) -> String {
    chrono::Utc::now().format(fmt).to_string()
}

/// The text of `$HOME`, or "/" when unset.
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// Count regular files without following links. The workbench caps the walk for very large workspaces.
pub(crate) fn inventory(path: &Path, limit: usize) -> (u64, usize) {
    let Ok(root_meta) = path.symlink_metadata() else { return (0, 0) };
    if root_meta.is_file() {
        return (root_meta.len(), usize::from(limit > 0));
    }
    if !root_meta.is_dir() {
        return (0, 0);
    }
    let mut stack = vec![path.to_owned()];
    let (mut bytes, mut count) = (0u64, 0);
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                if let Ok(meta) = entry.metadata() {
                    bytes = bytes.saturating_add(meta.len());
                }
                count += 1;
                if count >= limit {
                    return (bytes, count);
                }
            }
        }
    }
    (bytes, count)
}

/// Look up a program on PATH, like `shutil.which`.
pub fn which(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let p = dir.join(name);
        if let Ok(meta) = fs::metadata(&p) {
            if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                return Some(p);
            }
        }
    }
    None
}

/// Truncate a string to at most `n` characters (not bytes).
pub fn clip(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_owned();
    }
    match s.char_indices().nth(n) {
        Some((i, _)) => s[..i].to_owned(),
        None => s.to_owned(),
    }
}

/// Shorthand for building a JSON object from pairs in order.
#[macro_export]
macro_rules! obj {
    ($($k:expr => $v:expr),* $(,)?) => {{
        #[allow(unused_mut)]
        let mut m = serde_json::Map::new();
        $( m.insert(($k).to_string(), serde_json::Value::from($v)); )*
        serde_json::Value::Object(m)
    }};
}

/// `d.get(k)` as a string slice, "" when absent or not a string.
pub fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// Python truthiness of a JSON value.
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Python's `str.splitlines()`: besides `\n` and `\r\n`, a lone `\r`, `\x0b`, `\x0c`, `\x1c` to `\x1e`, U+0085,
/// U+2028 and U+2029 end a line too. Use it where the Python code calls `splitlines()`, so that both programs see
/// the same lines.
pub fn splitlines(text: &str) -> SplitLines<'_> {
    SplitLines(text)
}

/// The iterator of `splitlines`.
pub struct SplitLines<'a>(&'a str);

impl<'a> Iterator for SplitLines<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        if self.0.is_empty() {
            return None;
        }
        let b = self.0.as_bytes();
        let mut i = 0usize;
        while i < b.len() {
            match b[i] {
                b'\n' | 0x0b | 0x0c | 0x1c..=0x1e => {
                    let line = &self.0[..i];
                    self.0 = &self.0[i + 1..];
                    return Some(line);
                }
                b'\r' => {
                    let line = &self.0[..i];
                    let skip = if i + 1 < b.len() && b[i + 1] == b'\n' { 2 } else { 1 };
                    self.0 = &self.0[i + skip..];
                    return Some(line);
                }
                0xc2 if i + 1 < b.len() && b[i + 1] == 0x85 => {
                    let line = &self.0[..i];
                    self.0 = &self.0[i + 2..];
                    return Some(line);
                }
                0xe2 if i + 2 < b.len() && b[i + 1] == 0x80 && (b[i + 2] == 0xa8 || b[i + 2] == 0xa9) => {
                    let line = &self.0[..i];
                    self.0 = &self.0[i + 3..];
                    return Some(line);
                }
                _ => i += 1,
            }
        }
        Some(std::mem::take(&mut self.0))
    }
}

/// The separator used for token and character counts in Freehand's interface.
pub fn commas(mut n: u64) -> String {
    let mut buf = [0u8; 27];
    let mut i = buf.len();
    let mut digits = 0u8;
    loop {
        if digits > 0 && digits.is_multiple_of(3) {
            i -= 1;
            buf[i] = b',';
        }
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        digits += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[i..]).unwrap().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_matches_original_regex_on_edge_cases() {
        let re = regex::Regex::new(concat!(
            r"(?:\x1b\[|\x{9b})[0-9;?<>=]*[ -/]*[@-~]",
            r"|(?:\x1b\]|\x{9d})[^\x07\x1b\x{9c}]*(?:\x07|\x1b\\|\x{9c})",
            r"|\x1b[()][A-Z0-9]|[\x00-\x08\x0b-\x1f\x7f-\x{9f}]"
        ))
        .unwrap();
        let cases = [
            "plain text\nwith\ttabs",
            "\x1b[31mred\x1b[0m",
            "\x1b[?2004hhello\x1b[?2004l",
            "\x1b]0;title\x07ok\x1b]8;;https://x\x1b\\link\x1b]8;;\x1b\\",
            "\u{9b}38;5;196m8bit\u{9d}osc\u{9c}after",
            "\x1b(B\x1b)0charset\x00\x07\x08\x0b\x0c\x1f\x7f\u{80}\u{9f}\u{a0}café😀",
            "incomplete \x1b[123 and \x1b]unterminated and \x1b(a",
        ];
        for text in cases {
            assert_eq!(clean(text), re.replace_all(text, "").into_owned(), "{text:?}");
        }
        assert!(matches!(clean_cow("hello\n\tworld café 😀"), Cow::Borrowed(_)));
    }

    #[test]
    fn splitlines_ends_lines_where_python_does() {
        // Each expected list is what Python 3.12 returned for the same text.
        let cases: [(&str, &[&str]); 13] = [
            ("", &[]),
            ("a", &["a"]),
            ("a\n", &["a"]),
            ("a\n\n", &["a", ""]),
            ("\n", &[""]),
            ("a\r\nb", &["a", "b"]),
            ("a\rb", &["a", "b"]),
            ("a\n\rb", &["a", "", "b"]),
            ("a\r", &["a"]),
            ("\r\n", &[""]),
            ("a\r\r\nb", &["a", "", "b"]),
            ("1\x0b2\x0c3\x1c4\x1d5\x1e6\u{85}7\u{2028}8\u{2029}9", &["1", "2", "3", "4", "5", "6", "7", "8", "9"]),
            ("x\x1fy\x1b z", &["x\x1fy\x1b z"]),
        ];
        for (text, want) in cases {
            assert_eq!(splitlines(text).collect::<Vec<_>>(), want, "{text:?}");
        }
    }

    #[test]
    fn sha_matches_known_digest() {
        assert_eq!(sha_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn commas_formats_boundaries() {
        assert_eq!(commas(0), "0");
        assert_eq!(commas(999), "999");
        assert_eq!(commas(1000), "1,000");
        assert_eq!(commas(1_234_567_890), "1,234,567,890");
    }

    #[test]
    fn write_json_is_python_layout() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.json");
        let raw = write_json(&p, &serde_json::json!({"a": "é", "b": [1]})).unwrap();
        assert_eq!(String::from_utf8(raw).unwrap(), "{\n \"a\": \"é\",\n \"b\": [\n  1\n ]\n}\n");
    }

    #[test]
    fn try_lock_reports_a_held_lock() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("l.lock");
        let first = FileLock::try_exclusive(&p).unwrap();
        assert!(first.is_some());
        // flock locks are per open file description: a second open in this process is refused while held.
        assert!(FileLock::try_exclusive(&p).unwrap().is_none());
        drop(first);
        assert!(FileLock::try_exclusive(&p).unwrap().is_some());
    }
}
