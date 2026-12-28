//! Freeze local transcript images once and expand their session-relative references only for requests.
//!
//! The model names a file ("path", or a file path where a URL goes). The file can change or disappear later, so the
//! transcript keeps `freehand-image:<sha256>` and the bytes live in the session's `image-blobs` directory.

use super::images::image_mime;
use super::providers::{ANTHROPIC, RESPONSES};
use crate::util;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

pub const PREFIX: &str = "freehand-image:";
pub const DIRECTORY: &str = "image-blobs";
pub const MAX_BYTES: usize = 20_000_000;

type Reply<T> = Result<T, String>;

fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        std::array::from_fn(|i| (0..8).fold(i as u32, |c, _| if c & 1 == 1 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }))
    });
    !data.iter().fold(!0u32, |c, b| table[((c ^ *b as u32) & 0xFF) as usize] ^ (c >> 8))
}

fn be32(data: &[u8], at: usize) -> usize {
    u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) as usize
}

/// Check chunk boundaries and checksums without decompressing untrusted pixel data.
fn complete_png(data: &[u8]) -> bool {
    if data.get(8..16) != Some(b"\x00\x00\x00\x0dIHDR") {
        return false;
    }
    let (mut pos, mut has_pixels) = (8, false);
    while pos + 12 <= data.len() {
        let size = be32(data, pos);
        let kind = &data[pos + 4..pos + 8];
        let end = pos + 8 + size;
        if end + 4 > data.len() || crc32(&data[pos + 4..end]) as usize != be32(data, end) {
            return false;
        }
        has_pixels |= kind == b"IDAT" && size > 0;
        if kind == b"IEND" {
            return has_pixels && size == 0;
        }
        pos = end + 4;
    }
    false
}

fn find(data: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    data.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|i| i + from)
}

/// A screenshot can have a valid signature while still being written. Check framing, not pixel decoding.
pub fn looks_complete(data: &[u8]) -> bool {
    match image_mime(data) {
        "image/png" => complete_png(data),
        "image/jpeg" => find(data, b"\xff\xda", 0).is_some_and(|scan| find(data, b"\xff\xd9", scan + 8).is_some()),
        "image/gif" => find(data, b"\x2c", 13).is_some_and(|frame| find(data, b"\x00;", frame + 11).is_some()),
        "image/webp" => {
            let end = 8 + u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
            20 < end && end <= data.len() && matches!(&data[12..16], b"VP8 " | b"VP8L" | b"VP8X")
        }
        _ => false,
    }
}

/// An I/O error in the system's words only: a path or an error number does not help the model.
fn io_reason(e: std::io::Error) -> String {
    match e.raw_os_error() {
        Some(_) => e.to_string().split(" (os error").next().unwrap_or_default().to_string(),
        None => "could not read image".into(),
    }
}

fn read(path: &Path, limit: usize) -> Reply<Vec<u8>> {
    // Pipes and devices can block a model call indefinitely; only regular files are attachments.
    if !path.is_file() {
        return Err("image does not exist or is not a regular file.".into());
    }
    let mut data = vec![];
    std::fs::File::open(path).and_then(|f| f.take(limit as u64 + 1).read_to_end(&mut data)).map_err(io_reason)?;
    if data.len() > limit {
        return Err("image is too large.".into());
    }
    if !looks_complete(&data) {
        return Err("not a supported PNG, JPEG, GIF or WEBP image.".into());
    }
    Ok(data)
}

fn local_path(raw: &str) -> Reply<String> {
    let mut raw = raw.to_string();
    if raw.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:")) {
        let rest = raw[5..].split(['?', '#']).next().unwrap_or_default();
        let (host, path) = match rest.strip_prefix("//") {
            Some(r) => r.split_at(r.find('/').unwrap_or(r.len())),
            None => ("", rest),
        };
        if !(host.is_empty() || host.eq_ignore_ascii_case("localhost")) || !path.starts_with('/') {
            return Err("not a local file URL.".into());
        }
        raw = percent_encoding::percent_decode_str(path)
            .decode_utf8()
            .map_err(|_| "not a local file URL.".to_string())?
            .into_owned();
    }
    if raw.contains('\0') {
        return Err("local image path contains a NUL byte.".into());
    }
    Ok(raw)
}

/// `Path.resolve()`: symbolic links followed as far as the path exists, the rest cleaned up by name.
pub(crate) fn resolve(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => {
                out.push(other);
                if let Ok(real) = out.canonicalize() {
                    out = real;
                }
            }
        }
    }
    out
}

fn is_link(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink())
}

/// The bytes of an image the model or the person named, from the folders a session may attach images from.
pub fn local_data(raw: &str, workdir: &Path, home: Option<&Path>, limit: usize) -> Reply<Vec<u8>> {
    let raw = local_path(raw)?;
    let named = match raw.strip_prefix('~') {
        Some("") => util::home_dir(),
        Some(rest) if rest.starts_with('/') => util::home_dir().join(rest.trim_start_matches('/')),
        _ => PathBuf::from(&raw),
    };
    let path = resolve(&workdir.join(named));
    let mut roots = vec![workdir.to_path_buf(), std::env::temp_dir(), PathBuf::from("/tmp")];
    roots.extend(home.map(|h| h.join("images")).filter(|p| !is_link(p)));
    if !roots.iter().map(|r| resolve(r)).any(|root| path != root && path.starts_with(&root)) {
        return Err("image is outside the working, attachment and temporary directories.".into());
    }
    read(&path, limit)
}

fn store(home: &Path, data: &[u8]) -> Reply<String> {
    use std::os::unix::fs::DirBuilderExt;
    let folder = home.join(DIRECTORY);
    match std::fs::DirBuilder::new().mode(0o700).create(&folder) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(io_reason(e)),
        _ => {}
    }
    if is_link(&folder) {
        return Err("invalid image storage directory.".into());
    }
    let digest = util::sha_hex(data);
    let target = folder.join(&digest);
    if !target.exists() {
        // Publish a complete snapshot even if a different process opens the conversation during the write.
        let mut file = tempfile::NamedTempFile::new_in(&folder).map_err(io_reason)?;
        file.write_all(data).map_err(io_reason)?;
        file.persist(&target).map_err(|e| io_reason(e.error))?;
    }
    Ok(format!("{PREFIX}{digest}"))
}

/// The URL or path an image part names; None for inline base64 data and for parts that name nothing.
fn url_of(block: &Map<String, Value>) -> Option<&str> {
    let path = || block.get("path").and_then(Value::as_str);
    let found = match block.get("type").and_then(Value::as_str)? {
        "image" => {
            let source = block.get("source").and_then(Value::as_object);
            let field = |k: &str| source.and_then(|s| s.get(k)).and_then(Value::as_str).filter(|v| !v.is_empty());
            match field("type") {
                Some("base64") if field("data").is_some() => return None,
                Some("url") if field("url").is_some() => field("url"),
                _ => path(),
            }
        }
        "image_url" | "input_image" => {
            let mut raw = block.get("image_url");
            while let Some(Value::Object(m)) = raw {
                raw = m.get("url").filter(|v| util::truthy(Some(v))).or_else(|| m.get("image_url"));
            }
            match raw {
                Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
                Some(v) if util::truthy(Some(v)) => None,
                _ => path(),
            }
        }
        _ => None,
    };
    found.filter(|u| !u.is_empty())
}

type Convert<'a> = dyn FnMut(&str) -> Reply<Option<String>> + 'a;

/// One content part with its image replaced, or None when it stays as it is.
fn part(block: &Value, provider: &str, convert: &mut Convert, inline: bool) -> Option<Value> {
    let m = block.as_object()?;
    if m.get("type").and_then(Value::as_str) == Some("tool_result") && m.get("content").is_some_and(Value::is_array) {
        return message(block, provider, convert, inline);
    }
    let base64 = m
        .get("source")
        .filter(|s| inline && m["type"] == "image" && s.get("type").and_then(Value::as_str) == Some("base64"))
        .map(|s| format!("data:{};base64,{}", util::s(s, "media_type"), util::s(s, "data")));
    let url = match &base64 {
        Some(u) => u.as_str(),
        None => url_of(m)?,
    };
    let cached = |mut v: Value| {
        if let Some(c) = m.get("cache_control") {
            v["cache_control"] = c.clone();
        }
        v
    };
    let value = match convert(url) {
        Ok(None) => return None,
        Ok(Some(v)) => v,
        Err(reason) => {
            let kind = if provider == RESPONSES { "input_text" } else { "text" };
            return Some(cached(json!({"type": kind, "text": format!("[harness] image not sent: {reason}")})));
        }
    };
    let detail = match m.get("image_url") {
        Some(Value::Object(u)) => u.get("detail").or_else(|| m.get("detail")),
        _ => m.get("detail"),
    };
    let detail = detail.filter(|d| matches!(d.as_str(), Some("auto" | "low" | "high")));
    Some(if provider == ANTHROPIC {
        let source = match value.strip_prefix("data:").and_then(|v| v.split_once(";base64,")) {
            Some((mime, data)) => json!({"type": "base64", "media_type": mime, "data": data}),
            None => json!({"type": "url", "url": value}),
        };
        cached(json!({"type": "image", "source": source}))
    } else if provider == RESPONSES {
        let mut v = json!({"type": "input_image", "image_url": value});
        if let Some(d) = detail {
            v["detail"] = d.clone();
        }
        v
    } else {
        let mut v = json!({"type": "image_url", "image_url": {"url": value}});
        if let Some(d) = detail {
            v["image_url"]["detail"] = d.clone();
        }
        cached(v)
    })
}

fn message(item: &Value, provider: &str, convert: &mut Convert, inline: bool) -> Option<Value> {
    let old = item.get("content")?.as_array()?;
    let new: Vec<Option<Value>> = old.iter().map(|b| part(b, provider, convert, inline)).collect();
    if new.iter().all(Option::is_none) {
        return None;
    }
    let content = old.iter().zip(new).map(|(b, n)| n.unwrap_or_else(|| b.clone())).collect();
    let mut out = item.as_object()?.clone();
    out.insert("content".into(), Value::Array(content));
    Some(Value::Object(out))
}

/// Replace images in user messages; the changed items by index. Never interpret a path in free text, an assistant
/// response, or a tool's arguments as an attachment.
fn replace(items: &[Value], provider: &str, convert: &mut Convert, inline: bool) -> Vec<(usize, Value)> {
    items
        .iter()
        .enumerate()
        .filter(|(_, m)| m.get("role").and_then(Value::as_str) == Some("user"))
        .filter_map(|(i, m)| message(m, provider, convert, inline).map(|v| (i, v)))
        .collect()
}

/// `^[a-zA-Z][a-zA-Z0-9+.-]*:`
fn has_scheme(url: &str) -> bool {
    url.split_once(':').is_some_and(|(s, _)| {
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    })
}

fn freeze(url: &str, home: &Path, cfg: &util::Obj, pending: bool) -> Reply<Option<String>> {
    if pending && url.starts_with("data:image/") {
        if let Some((_, b64)) = url.split_once(";base64,") {
            let data = STANDARD.decode(b64).map_err(|_| "invalid or oversized image attachment.".to_string())?;
            if data.len() > MAX_BYTES || !looks_complete(&data) {
                return Err("invalid or oversized image attachment.".into());
            }
            return store(home, &data).map(Some);
        }
    }
    if has_scheme(url) && !url.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:")) {
        return Ok(None);
    }
    let workdir = cfg.get("workdir").and_then(Value::as_str).filter(|w| !w.is_empty()).unwrap_or("/app");
    let cap = cfg.get("image_max_bytes").and_then(Value::as_u64).filter(|n| *n > 0);
    let limit = cap.map_or(MAX_BYTES, |n| (n as usize).min(MAX_BYTES));
    local_data(url, Path::new(workdir), Some(home), limit).and_then(|data| store(home, &data)).map(Some)
}

/// Snapshot every local image the transcript names, in place. Returns whether anything changed.
pub fn capture(items: &mut [Value], provider: &str, home: &Path, cfg: &util::Obj) -> bool {
    let changed = replace(items, provider, &mut |url| freeze(url, home, cfg, false), false);
    let any = !changed.is_empty();
    for (i, v) in changed {
        items[i] = v;
    }
    any
}

/// A message about to be sent, with its inline attachments stored as snapshots too.
pub fn capture_pending(item: Value, provider: &str, home: &Path, cfg: &util::Obj) -> Value {
    message(&item, provider, &mut |url| freeze(url, home, cfg, true), true).unwrap_or(item)
}

/// The items as a request carries them, with snapshots as inline data; None when the transcript holds no snapshot.
pub fn outgoing(items: &[Value], provider: &str, home: &Path) -> Option<Vec<Value>> {
    let mut encoded: HashMap<String, String> = HashMap::new();
    let changed = replace(
        items,
        provider,
        &mut |url| {
            if !url.starts_with(PREFIX) {
                return Ok(None);
            }
            if let Some(v) = encoded.get(url) {
                return Ok(Some(v.clone()));
            }
            let value = inline(url, home)?;
            encoded.insert(url.into(), value.clone());
            Ok(Some(value))
        },
        false,
    );
    if changed.is_empty() {
        return None;
    }
    let mut out = items.to_vec();
    for (i, v) in changed {
        out[i] = v;
    }
    Some(out)
}

/// The bytes behind a `freehand-image:` reference of the session in `home`.
pub fn stored(url: &str, home: &Path) -> Reply<Vec<u8>> {
    let digest = url.strip_prefix(PREFIX).unwrap_or_default();
    let folder = home.join(DIRECTORY);
    let valid = digest.len() == 64 && digest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !valid || is_link(&folder) || is_link(&folder.join(digest)) {
        return Err("invalid image snapshot.".into());
    }
    let data = read(&folder.join(digest), MAX_BYTES)?;
    if util::sha_hex(&data) != digest {
        return Err("image snapshot has changed.".into());
    }
    Ok(data)
}

/// A `freehand-image:` reference as a data: URL.
pub fn inline(url: &str, home: &Path) -> Reply<String> {
    let data = stored(url, home)?;
    Ok(format!("data:{};base64,{}", image_mime(&data), STANDARD.encode(&data)))
}

#[cfg(test)]
pub(crate) fn test_png() -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let ihdr = [0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0];
    for (kind, body) in [(b"IHDR", &ihdr[..]), (b"IDAT", b"x"), (b"IEND", b"")] {
        out.extend((body.len() as u32).to_be_bytes());
        let chunk = [&kind[..], body].concat();
        out.extend(&chunk);
        out.extend(crc32(&chunk).to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(dir: &Path) -> util::Obj {
        json!({"workdir": dir.to_string_lossy()}).as_object().unwrap().clone()
    }

    #[test]
    fn a_local_image_survives_its_source_and_is_sent_inline() {
        let dir = tempfile::tempdir().unwrap();
        let (home, work) = (dir.path().join("s"), dir.path().join("w"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("a.png"), test_png()).unwrap();
        for (provider, block) in [
            (ANTHROPIC, json!({"type": "image", "path": "a.png", "cache_control": {"type": "ephemeral"}})),
            (RESPONSES, json!({"type": "input_image", "image_url": "a.png", "detail": "low"})),
            ("openai-chat", json!({"type": "image_url", "image_url": {"url": "a.png", "detail": "high"}})),
        ] {
            let mut items = vec![json!({"role": "user", "content": [block]})];
            std::fs::write(work.join("a.png"), test_png()).unwrap();
            assert!(capture(&mut items, provider, &home, &cfg(&work)));
            std::fs::remove_file(work.join("a.png")).unwrap();
            assert!(!capture(&mut items, provider, &home, &cfg(&work)), "a snapshot stays as it is");
            assert!(items[0].to_string().contains(PREFIX));
            let sent = outgoing(&items, provider, &home).unwrap();
            assert!(!sent[0].to_string().contains(PREFIX));
            let part = &sent[0]["content"][0];
            match provider {
                ANTHROPIC => {
                    assert_eq!(part["source"]["media_type"], "image/png");
                    assert_eq!(part["cache_control"]["type"], "ephemeral");
                }
                RESPONSES => assert_eq!(part["detail"], "low"),
                _ => assert_eq!(part["image_url"]["detail"], "high"),
            }
        }
    }

    #[test]
    fn unsafe_unfinished_and_missing_images_become_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("w");
        std::fs::create_dir_all(&work).unwrap();
        let png = test_png();
        std::fs::write(work.join("half.png"), &png[..png.len() - 6]).unwrap();
        for (path, why) in [
            ("half.png", "not a supported"),
            ("gone.png", "does not exist"),
            ("/etc/hosts", "outside the working"),
            ("file://elsewhere/a.png", "not a local file URL"),
        ] {
            let mut items = vec![json!({"role": "user", "content": [{"type": "input_image", "image_url": path}]})];
            assert!(capture(&mut items, RESPONSES, dir.path(), &cfg(&work)));
            let part = &items[0]["content"][0];
            assert_eq!(part["type"], "input_text");
            assert!(part["text"].as_str().unwrap().contains(why), "{part}");
        }
    }

    #[test]
    fn only_image_parts_of_user_messages_are_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.png"), test_png()).unwrap();
        let mut items = vec![
            json!({"role": "assistant", "content": [{"type": "input_image", "image_url": "a.png"}]}),
            json!({"role": "user", "content": [{"type": "input_text", "text": "a.png"}]}),
            json!({"role": "user", "content": [{"type": "input_image", "image_url": "https://example.org/a.png"}]}),
        ];
        assert!(!capture(&mut items, RESPONSES, dir.path(), &cfg(dir.path())));
    }

    #[test]
    fn a_changed_snapshot_is_not_sent() {
        let dir = tempfile::tempdir().unwrap();
        let url = store(dir.path(), &test_png()).unwrap();
        let file = dir.path().join(DIRECTORY).join(&url[PREFIX.len()..]);
        std::fs::write(&file, [test_png(), vec![0]].concat()).unwrap();
        assert_eq!(stored(&url, dir.path()).unwrap_err(), "image snapshot has changed.");
        assert!(stored("freehand-image:../../etc/passwd", dir.path()).is_err());
    }
}
