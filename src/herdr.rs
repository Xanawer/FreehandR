//! What a herdr-core terminal needs from us: the state of a turn, the session's title and how to reopen it.
//!
//! A terminal that core can recover runs its program with `OSC7577_TOKEN`; that token is the only sign we are in one,
//! and it signs the resume report, so nothing else can claim our pane. The core reads three sequences from a program's
//! output: `OSC 7501` (state, app, title and a message), `OSC 2` (the window title) and `OSC 7577` (the resume
//! command). Everywhere else all of this does nothing.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Set by herdr-core for a terminal it can recover; the resume report is signed with it.
const TOKEN: &str = "OSC7577_TOKEN";
/// The name Herdr shows, and matches its program table against, so a pane reads "Freehand".
const APP: &str = "freehand";
/// The session this process is showing, once one is open: reports carry its title.
static SESSION: Mutex<Option<PathBuf>> = Mutex::new(None);

fn token() -> Option<&'static str> {
    static VALUE: OnceLock<Option<String>> = OnceLock::new();
    VALUE.get_or_init(|| std::env::var(TOKEN).ok().filter(|t| !t.is_empty())).as_deref()
}

/// True inside a terminal herdr-core runs, where a report reaches the window.
pub fn active() -> bool {
    token().is_some()
}

/// A session opened: the core learns its title, how to reopen it, and that we are ready for input.
pub fn begin(dir: &Path) {
    if !active() {
        return;
    }
    if let Ok(mut slot) = SESSION.lock() {
        *slot = Some(dir.to_path_buf());
    }
    window_title(&session_title());
    resume(dir);
    idle();
}

/// A turn started, or a queued message joined the one running.
pub fn working() {
    if active() {
        send(&status("working", "", ""));
    }
}

/// A turn ended: Herdr tells the person it is done, or shows it as idle once they look.
pub fn done() {
    if active() {
        send(&status("done", "", ""));
    }
}

/// Ready for input, with nothing waiting.
pub fn idle() {
    if active() {
        send(&status("idle", "", ""));
    }
}

/// Waiting on the person: a question, a permission or a sign-in.
pub fn blocked(kind: &str, msg: &str) {
    if active() {
        send(&status("blocked", kind, msg));
    }
}

/// The session's title changed (an automatic one or `/rename`): the tab follows it without waiting for a turn.
/// Another session's title is not ours to show.
pub fn refresh_title(dir: &Path) {
    let ours = SESSION.lock().ok().and_then(|slot| slot.clone()).is_some_and(|mine| same(mine.as_path(), dir));
    if active() && ours {
        window_title(&session_title());
    }
}

/// Both sides name the same folder, even when one was reached through a symlink.
fn same(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn send(sequence: &str) {
    if !active() || !io::stdout().is_terminal() {
        return;
    }
    let mut out = io::stdout().lock();
    let _ = out.write_all(sequence.as_bytes());
    let _ = out.flush();
}

/// One `OSC 7501` record: fields are `:`-separated and the first one is the state. Titles and messages are base64, as
/// the core decodes them; a record with a field it cannot read is dropped whole.
fn status(state: &str, kind: &str, msg: &str) -> String {
    let mut fields = vec![format!("state={state}"), format!("app={APP}")];
    if !kind.is_empty() {
        fields.push(format!("kind={kind}"));
    }
    let title = session_title();
    if !title.is_empty() {
        fields.push(format!("title={}", STANDARD.encode(title)));
    }
    if !msg.is_empty() {
        fields.push(format!("msg={}", STANDARD.encode(msg)));
    }
    format!("\x1b]7501;{}\x1b\\", fields.join(":"))
}

fn window_title(title: &str) {
    let text = if title.is_empty() { "FreehandR" } else { title };
    send(&format!("\x1b]2;{}\x07", text.replace(['\x07', '\x1b'], "")));
}

/// The command that reopens this session, signed so the core knows the pane's own program said it.
fn resume(dir: &Path) {
    let (Some(token), Some(command)) = (token(), command_name()) else { return };
    let id = session_id(dir);
    if id.is_empty() {
        return;
    }
    let argv = [command, "--resume".to_string(), id];
    let body = resume_body(&argv, std::process::id(), unix_time());
    let mac = Sha256::digest(format!("{body}:{token}"));
    send(&format!("\x1b]7577;{body}:mac={mac:x}\x1b\\"));
}

/// The signed part of a resume report: fields `:`-separated, each argument base64, joined by commas.
fn resume_body(argv: &[String], pid: u32, time: u64) -> String {
    let argv = argv.iter().map(|a| STANDARD.encode(a)).collect::<Vec<_>>().join(",");
    format!("pid={pid}:time={time}:argv={argv}")
}

fn unix_time() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

/// The core refuses a path or a dash here: it runs the first word from the person's `PATH`.
fn command_name() -> Option<String> {
    let name = Path::new(&std::env::args_os().next()?).file_name()?.to_string_lossy().into_owned();
    (!name.is_empty() && !name.starts_with('-')).then_some(name)
}

/// The title a session file holds, one line, empty until one is chosen.
fn session_title() -> String {
    let dir = SESSION.lock().ok().and_then(|slot| slot.clone());
    let Some(dir) = dir else { return String::new() };
    let data = crate::util::read_json(&dir.join("session.json")).ok();
    let title = data.as_ref().and_then(|d| d.get("title")).and_then(|v| v.as_str()).unwrap_or("");
    let line = title.lines().next().unwrap_or("");
    crate::session::clip_title(line.trim(), 80)
}

fn session_id(dir: &Path) -> String {
    let data = crate::util::read_json(&dir.join("session.json")).ok();
    data.as_ref()
        .and_then(|d| d.get("id"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_record_is_colon_separated_with_base64_strings() {
        if let Ok(mut slot) = SESSION.lock() {
            *slot = None;
        }
        assert_eq!(status("working", "", ""), "\x1b]7501;state=working:app=freehand\x1b\\");
        assert_eq!(
            status("blocked", "question", "Trust this folder?"),
            "\x1b]7501;state=blocked:app=freehand:kind=question:msg=VHJ1c3QgdGhpcyBmb2xkZXI/\x1b\\"
        );
        assert_eq!(status("idle", "", ""), "\x1b]7501;state=idle:app=freehand\x1b\\");
    }

    #[test]
    fn a_resume_report_signs_its_body_and_base64_each_argument() {
        let argv = ["freehandr".to_string(), "--resume".to_string(), "s1".to_string()];
        let body = resume_body(&argv, 42, 1795543200);
        assert_eq!(body, "pid=42:time=1795543200:argv=ZnJlZWhhbmRy,LS1yZXN1bWU=,czE=");
        let mac = Sha256::digest(format!("{body}:token"));
        assert_eq!(format!("{mac:x}"), "cffe748b91cd7fc66a8cc42d32e0f4346ea85886fab89a8aa2cb6bc07f84c531");
    }

    #[test]
    fn outside_a_herdr_terminal_nothing_is_written() {
        if let Ok(token) = std::env::var(TOKEN) {
            assert!(active(), "a token in the environment means a herdr terminal ({token})");
        } else {
            assert!(!active());
        }
    }
}
