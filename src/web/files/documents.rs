//! A reply may link a document. Only an authenticated, explicit action invokes a native viewer.
//! For HTML the app's origin returns source as JSON or an attachment and never an executable page.
use super::*;
use crate::util::s;
use crate::web::{preview::Previews, Hub};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::Duration;

pub(in crate::web) fn linked(c: &Conversation, raw: &str) -> Result<PathBuf> {
    resolve(c, &local_path(raw)?)
}

pub(super) fn local_path(raw: &str) -> Result<String> {
    let invalid = || Error::bad("That is not a local file path.");
    if raw.is_empty() || raw.chars().any(|v| v < ' ') {
        return Err(invalid());
    }
    let raw = if let Some((scheme, rest)) = raw.split_once(':') {
        if scheme.eq_ignore_ascii_case("file") {
            let local = if let Some(suffix) = rest.strip_prefix("//") {
                let end = suffix.find('/').ok_or_else(invalid)?;
                if !matches!(&suffix[..end], "" | "localhost") {
                    return Err(invalid());
                }
                &suffix[end..]
            } else {
                rest
            };
            if !local.starts_with('/') {
                return Err(invalid());
            }
            local.split(['?', '#']).next().unwrap_or_default()
        } else if scheme.starts_with(|ch: char| ch.is_ascii_alphabetic())
            && scheme.bytes().all(|ch| ch.is_ascii_alphanumeric() || b"+.-".contains(&ch))
        {
            return Err(invalid());
        } else {
            raw
        }
    } else {
        raw
    };
    let raw = percent_encoding::percent_decode_str(raw).decode_utf8().map_err(|_| invalid())?;
    if raw.starts_with("//") || raw.starts_with('\\') || raw.chars().any(|v| v < ' ') {
        return Err(invalid());
    }
    Ok(raw.into_owned())
}

/// The place itself, for a menu on a file that may not be read: only one named by a whole path, never the target of
/// a link.
fn location(c: &Conversation, raw: &str) -> Option<PathBuf> {
    let raw = local_path(raw).ok()?;
    let path = crate::web::sidebar::expand(&raw);
    let whole = path.is_absolute() && (!raw.starts_with('~') || raw.starts_with("~/"));
    (whole && path.is_file() && path.canonicalize().ok()? == path && c.workdir().is_dir()).then_some(path)
}

fn reveal_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Show in Finder"
    } else {
        "Show in folder"
    }
}

/// Open a file the person asked for with the application the system has for it.
pub(in crate::web) fn open_path(path: &Path) -> Result<()> {
    let mut cmd = Command::new(if cfg!(target_os = "macos") { "/usr/bin/open" } else { "xdg-open" });
    launch(cmd.arg(path))
}

fn launch(cmd: &mut Command) -> Result<()> {
    let out = crate::process::capture(cmd, &[], Duration::from_secs(10), 1024)
        .map_err(|_| Error::new(409, "The system could not open this file. Use Download or Copy path instead."))?;
    if !out.status.success() {
        return Err(Error::new(
            409,
            "The system could not open this file. Check that a suitable application is installed.",
        ));
    }
    Ok(())
}

fn info(path: &Path) -> Result<Value> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let ext = path.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    let ext = ext.as_str();
    let os_preview = matches!(ext, "pdf" | "png" | "jpg" | "jpeg" | "gif" | "webp" | "tif" | "tiff" | "bmp" | "heic");
    let can_open = (os_preview
        || matches!(
            ext,
            "txt"
                | "md"
                | "csv"
                | "tsv"
                | "json"
                | "log"
                | "rtf"
                | "docx"
                | "xlsx"
                | "pptx"
                | "odt"
                | "ods"
                | "odp"
                | "svg"
        ))
        && path.metadata()?.permissions().mode() & 0o111 == 0;
    let html = matches!(ext, "html" | "htm");
    let edit = html
        || matches!(name.as_ref(), "Makefile" | "Dockerfile")
        || matches!(
            ext,
            "txt"
                | "md"
                | "markdown"
                | "json"
                | "jsonl"
                | "log"
                | "csv"
                | "tsv"
                | "yaml"
                | "yml"
                | "toml"
                | "ini"
                | "cfg"
                | "xml"
                | "svg"
                | "css"
                | "scss"
                | "less"
                | "js"
                | "mjs"
                | "cjs"
                | "jsx"
                | "ts"
                | "tsx"
                | "py"
                | "pyi"
                | "rb"
                | "go"
                | "rs"
                | "java"
                | "c"
                | "h"
                | "cpp"
                | "hpp"
                | "cs"
                | "swift"
                | "kt"
                | "sh"
                | "bash"
                | "zsh"
                | "sql"
                | "r"
                | "vue"
                | "svelte"
        );
    let mac = cfg!(target_os = "macos");
    Ok(json!({"path":path,"name":name,"can_open":can_open,"can_browse":html,"can_edit":edit,
            "can_preview":can_open && mac && os_preview,
            "reveal_label":reveal_label()}))
}

fn preview(path: &Path, mut data: Value, previews: &Previews) -> Result<Value> {
    let ext = path.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    let ext = ext.as_str();
    let image = matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "webp");
    if matches!(ext, "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" | "zip") {
        return Err(Error::new(
            415,
            "This document type has no inline preview. Download it or open it with an app instead.",
        ));
    }
    let limit = if image {
        4_000_000
    } else if ext == "pdf" {
        30_000_000
    } else {
        2_000_000
    };
    let msg = if ext == "pdf" {
        "PDF preview is limited to 30 MB. Use Download or Open in app.".into()
    } else {
        format!(
            "This file is too large to preview (limit {} MB). Download it or open it with an app instead.",
            limit / 1_000_000
        )
    };
    if image || ext == "pdf" {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| Error::new(404, "This file could not be found or read."))?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(Error::missing());
        }
        if meta.len() > limit {
            return Err(Error::new(413, &msg));
        }
        if !image {
            let mut head = [0u8; 5];
            let mut got = 0;
            while got < head.len() {
                match file.read(&mut head[got..]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            if &head[..got] != b"%PDF-" {
                return Err(Error::new(415, "This file does not look like a PDF."));
            }
        }
        data["size"] = json!(meta.len());
        data["kind"] = json!(if image { "image" } else { "pdf" });
        return Ok(data);
    }
    let bytes = read(path, limit, &msg)?;
    data["size"] = json!(bytes.len());
    let binary =
        || Error::new(415, "This is a binary file or not UTF-8 text. Download it or open it with an app instead.");
    let text = std::str::from_utf8(&bytes).map_err(|_| binary())?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.chars().any(|c| c < ' ' && !matches!(c, '\n' | '\r' | '\t' | '\x0c')) {
        return Err(binary());
    }
    if matches!(ext, "csv" | "tsv") {
        csv_rows(&mut data, text, ext == "tsv")?;
        data["kind"] = json!("csv");
    } else {
        data["text"] = json!(text);
        data["kind"] = json!("text");
        if data["can_browse"] == true {
            data["kind"] = json!("html");
            data["preview_url"] = json!(previews.url(path)?);
        }
    }
    Ok(data)
}

impl Hub {
    pub(in crate::web) fn document(&self, c: &Conversation, action: &str, raw: &str) -> Result<Reply> {
        let path = linked(c, raw).map_err(|mut e| {
            if let Some(path) = location(c, raw).filter(|_| action == "file-info") {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                e.data["location"] = json!({"path":path,"name":name,"reveal_label":reveal_label()});
            }
            e
        })?;
        let data = info(&path)?;
        match action {
            "file-info" => Ok(Reply::json(&data)),
            "file-preview" => {
                let value = preview(&path, data.clone(), &self.previews).map_err(|mut err| {
                    err.data["file"] = data;
                    err
                })?;
                Ok(Reply::json(&value))
            }
            "pdf" => {
                if !path.extension().is_some_and(|v| v.eq_ignore_ascii_case("pdf")) {
                    return Err(Error::new(415, "Not a PDF."));
                }
                let body = read(&path, 30_000_000, "PDF is too large.")?;
                if !body.starts_with(b"%PDF-") {
                    return Err(Error::new(415, "This file does not look like a PDF."));
                }
                Ok(Reply::data("application/pdf", body)
                    .header("Content-Disposition", "inline")
                    .header("Content-Security-Policy", "sandbox; frame-ancestors 'self'"))
            }
            "download" => {
                let name = encoded(s(&data, "name"));
                let body =
                    read(&path, 100_000_000, "This file is too large to download here. Use Show in folder instead.")?;
                Ok(Reply::data("application/octet-stream", body)
                    .header("Content-Disposition", format!("attachment; filename=download; filename*=UTF-8''{name}"))
                    .header("Content-Security-Policy", "sandbox; default-src 'none'; frame-ancestors 'none'"))
            }
            _ => Err(Error::missing()),
        }
    }

    pub(in crate::web) fn file_action(&self, c: &Conversation, d: &Value) -> Result<Value> {
        let action = s(d, "action");
        let path = match linked(c, s(d, "path")) {
            Err(e) if action == "reveal" => location(c, s(d, "path")).ok_or(e)?,
            path => path?,
        };
        let info = if action == "reveal" { Value::Null } else { info(&path)? };
        let editor = d["editor"].as_str().unwrap_or("code");
        let app = match editor {
            "code" => "Visual Studio Code",
            "cursor" => "Cursor",
            "windsurf" => "Windsurf",
            "zed" => "Zed",
            _ => "",
        };
        match action {
            "open" if info["can_open"] != true => {
                return Err(Error::new(
                    415,
                    "This type of file is not opened automatically. Use Show in folder or Download instead.",
                ))
            }
            "preview" if info["can_preview"] != true => {
                return Err(Error::new(415, "Preview is available for PDFs and images on macOS."))
            }
            "browser" if info["can_browse"] != true => {
                return Err(Error::new(415, "Open in browser is available for HTML pages."))
            }
            "editor" if info["can_edit"] != true || app.is_empty() => {
                return Err(Error::new(415, "Choose a supported editor and a text or code file."))
            }
            "editor" | "open" | "preview" | "browser" | "reveal" => {}
            _ => return Err(Error::bad("Unknown file action.")),
        }
        let mut cmd = if cfg!(target_os = "macos") {
            let mut cmd = Command::new("/usr/bin/open");
            match action {
                "editor" => {
                    cmd.args(["-a", app]);
                }
                "preview" => {
                    cmd.args(["-a", "Preview"]);
                }
                "reveal" => {
                    cmd.arg("-R");
                }
                _ => {}
            }
            cmd
        } else if action == "editor" {
            Command::new(editor)
        } else {
            Command::new("xdg-open")
        };
        match action {
            "browser" => cmd.arg(self.previews.url(&path)?),
            "reveal" if !cfg!(target_os = "macos") => cmd.arg(path.parent().unwrap()),
            _ => cmd.arg(path),
        };
        launch(&mut cmd)?;
        Ok(json!({"ok":true}))
    }
}

pub(in crate::web) fn csv_rows(data: &mut Value, text: &str, tsv: bool) -> Result<()> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .delimiter(if tsv { b'\t' } else { b',' })
        .from_reader(text.as_bytes());
    let mut rows = vec![];
    for record in reader.records().take(1001) {
        let row = record.map_err(|_| Error::new(415, "The CSV could not be parsed."))?;
        if row.iter().any(|cell| cell.chars().count() > 131072) {
            return Err(Error::new(415, "The CSV could not be parsed."));
        }
        rows.push(row.iter().take(100).map(String::from).collect::<Vec<_>>());
    }
    data["cut"] = json!(rows.len() > 1000);
    rows.truncate(1000);
    data["rows"] = json!(rows);
    Ok(())
}
