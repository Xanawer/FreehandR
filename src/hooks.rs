//! Lifecycle commands come exclusively from the person's settings. Re-read them for each event.
//! Unnamed files keep hook output out of the terminal and avoid waiting for a descendant holding a pipe.
use crate::runtime::agent::Agent;
use crate::{pyjson, session, util};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const EVENTS: &[&str] = &["on_session_start", "on_session_end", "pre_bash", "post_bash", "post_turn"];

struct Spec {
    command: String,
    timeout: f64,
}

fn specs(raw: &Value) -> Vec<Spec> {
    let entries = raw.as_array().map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(raw));
    entries
        .iter()
        .filter_map(|v| {
            let cmd = v.as_str().or_else(|| v["command"].as_str())?.trim();
            if cmd.is_empty() {
                return None;
            }
            let t = &v["timeout_s"];
            let timeout = t
                .as_f64()
                .or_else(|| t.as_str()?.trim().parse().ok())
                .filter(|t| t.is_finite())
                .unwrap_or(15.0)
                .clamp(1.0, 120.0);
            Some(Spec { command: cmd.into(), timeout })
        })
        .collect()
}

fn reason(mut file: File) -> Option<String> {
    file.rewind().ok()?;
    let mut bytes = vec![];
    file.take(64 * 1024).read_to_end(&mut bytes).ok()?;
    let text = util::clip(String::from_utf8_lossy(&bytes).trim(), 1000);
    (!text.is_empty()).then_some(text)
}

struct Ended {
    /// None when it ran out of time.
    status: Option<ExitStatus>,
    out: Option<File>,
    err: Option<File>,
}

fn launch(spec: &Spec, body: &[u8], cwd: &Path, capture: bool) -> io::Result<Ended> {
    let mut stdin = tempfile::tempfile()?;
    stdin.write_all(body)?;
    stdin.rewind()?;
    let (stdout_file, stderr_file) =
        if capture { (Some(tempfile::tempfile()?), Some(tempfile::tempfile()?)) } else { (None, None) };
    let mut command = Command::new("/bin/sh");
    if cwd.is_dir() {
        command.current_dir(cwd);
    }
    command.arg("-c").arg(&spec.command).process_group(0).stdin(stdin);
    if let (Some(out), Some(err)) = (&stdout_file, &stderr_file) {
        command.stdout(out.try_clone()?).stderr(err.try_clone()?);
    } else {
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    let mut child = command.spawn()?;
    let limit = Instant::now() + Duration::from_secs_f64(spec.timeout);
    let mut poll = Duration::from_micros(250);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let now = Instant::now();
        if now >= limit {
            // Only the group created for this invocation is signalled. The leader has not been reaped.
            crate::platform::signal_group(&child, rustix::process::Signal::KILL);
            let _ = child.wait();
            return Ok(Ended { status: None, out: None, err: None });
        }
        std::thread::sleep(poll.min(limit - now));
        poll = (poll * 2).min(Duration::from_millis(10));
    };
    Ok(Ended { status: Some(status), out: stdout_file, err: stderr_file })
}

fn execute(spec: Spec, body: &[u8], cwd: &Path, blocking: bool) -> io::Result<Option<String>> {
    let Ended { status, out: stdout_file, err: stderr_file } = launch(&spec, body, cwd, blocking)?;
    let Some(status) = status else { return Ok(Some(format!("hook timed out after {}s", spec.timeout))) };
    if !blocking || status.success() {
        return Ok(None);
    }
    let code = status.code().unwrap_or_else(|| -status.signal().unwrap_or(1));
    let msg = stderr_file
        .and_then(reason)
        .or_else(|| stdout_file.and_then(reason))
        .unwrap_or_else(|| format!("hook exited with status {code}"));
    Ok(Some(msg))
}

fn run_with(event: &str, dir: &Path, cwd: &Path, build_extra: impl FnOnce() -> Value) -> Option<String> {
    let settings = session::load_settings_arc();
    let hooks = specs(settings.get("hooks")?.get(event)?);
    if hooks.is_empty() {
        return None;
    }
    let mut data = json!({"event":event,"session":dir.file_name()?.to_string_lossy(),"cwd":cwd.to_string_lossy()});
    if let Value::Object(fields) = build_extra() {
        data.as_object_mut().unwrap().extend(fields)
    }
    let body = pyjson::to_string(&data, pyjson::UNICODE) + "\n";
    let blocking = event == "pre_bash";
    for spec in hooks {
        match execute(spec, body.as_bytes(), cwd, blocking) {
            Ok(Some(why)) if blocking => return Some(why),
            Err(e) if blocking => return Some(format!("hook could not run ({e})")),
            _ => {}
        }
    }
    None
}

pub fn workdir(dir: &Path) -> PathBuf {
    // The runtime does not read config.json until start. The caller may be resuming from another directory.
    util::read_json(&dir.join("config.json"))
        .ok()
        .and_then(|cfg| cfg["workdir"].as_str().filter(|s| !s.is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

pub fn attach(agent: &mut Agent, cwd: &Path) {
    let (dir, work) = (agent.h.clone(), cwd.to_owned());
    agent.pre_bash_hook = Some(Box::new(move |cmd| run_with("pre_bash", &dir, &work, || json!({"command":cmd}))));
    let (dir, work) = (agent.h.clone(), cwd.to_owned());
    agent.post_bash_hook = Some(Box::new(move |cmd, rc, secs| {
        run_with(
            "post_bash",
            &dir,
            &work,
            || json!({"command":cmd,"exit_code":rc,"duration_s":util::float(util::round(secs,3))}),
        );
    }));
    run_with("on_session_start", &agent.h, cwd, || Value::Null);
}

pub fn post_turn(dir: &Path, cwd: &Path, status: &str, secs: f64) {
    run_with("post_turn", dir, cwd, || json!({"status":status,"elapsed_s":util::float(util::round(secs,1))}));
}

/// The terminal leaves a session, or ends.
pub fn session_end(dir: &Path, cwd: &Path) {
    run_with("on_session_end", dir, cwd, || Value::Null);
}

/// The person's status-line command: the `status_line` setting, or `footer_command`. An older boolean `status_line`
/// means something else and names no command.
fn status_command() -> Option<(Spec, Option<Duration>)> {
    let settings = session::load_settings_arc();
    ["status_line", "footer_command"].iter().find_map(|key| {
        let raw = settings.get(*key)?;
        let command = raw.as_str().or_else(|| raw["command"].as_str())?.trim();
        if command.is_empty() {
            return None;
        }
        let number = |k: &str| raw.get(k).and_then(Value::as_f64).filter(|n| n.is_finite());
        let timeout = number("timeout_s").unwrap_or(5.0).clamp(0.1, 120.0);
        let refresh = number("refresh_s").filter(|n| *n > 0.0).map(|n| Duration::from_secs_f64(n.clamp(1.0, 86400.0)));
        Some((Spec { command: command.into(), timeout }, refresh))
    })
}

/// The first line it prints. A failure, a timeout or empty output shows nothing and never fails a turn.
fn status_line(spec: &Spec, payload: &Value, cwd: &Path) -> Option<String> {
    let body = pyjson::to_string(payload, pyjson::UNICODE) + "\n";
    let ended = launch(spec, body.as_bytes(), cwd, true).ok()?;
    let mut out = ended.out.filter(|_| ended.status.is_some_and(|s| s.success()))?;
    out.rewind().ok()?;
    let mut bytes = vec![];
    out.take(64 * 1024).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes).replace('\r', "");
    text.split('\n').next().filter(|l| !l.trim().is_empty()).map(str::to_string)
}

/// Runs the status-line command beside the interface, one at a time: it never holds up typing. The model does not
/// see what it prints.
#[derive(Default)]
pub struct StatusLine {
    line: Arc<Mutex<Option<String>>>,
    running: Option<std::thread::JoinHandle<()>>,
    /// Something changed since the last run.
    due: bool,
    last: Option<Instant>,
}

impl StatusLine {
    pub fn trigger(&mut self) {
        self.due = true;
    }

    pub fn line(&self) -> Option<String> {
        self.line.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Called as the screen draws. `payload` is what the session knows about itself, and the folder to run in.
    pub fn tick(&mut self, idle: bool, payload: impl FnOnce() -> (Value, PathBuf)) {
        if self.running.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        let Some((spec, refresh)) = status_command() else {
            *self.line.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return;
        };
        let again = refresh.is_some_and(|every| idle && self.last.is_some_and(|t| t.elapsed() >= every));
        if !self.due && !again {
            return;
        }
        (self.due, self.last) = (false, Some(Instant::now()));
        let ((payload, cwd), line) = (payload(), self.line.clone());
        let work = move || {
            let found = status_line(&spec, &payload, &cwd);
            *line.lock().unwrap_or_else(|e| e.into_inner()) = found;
        };
        self.running = std::thread::Builder::new().name("freehand-status-line".into()).spawn(work).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_entries_are_ignored_and_timeouts_are_bounded() {
        let values = specs(&json!([1,null," "," touch example ",{"command":"a","timeout_s":-1},
            {"command":"b","timeout_s":"125"},{"command":"c","timeout_s":"invalid"}]));
        assert_eq!(values[0].command, "touch example");
        assert_eq!(values.iter().map(|s| s.timeout).collect::<Vec<_>>(), [15.0, 1.0, 120.0, 15.0]);
    }
    #[test]
    fn only_blocking_failures_have_a_reason_and_error_text_wins() {
        let d = tempfile::tempdir().unwrap();
        let test = |cmd: &str, blocking| {
            execute(Spec { command: cmd.into(), timeout: 0.2 }, b"{}\n", d.path(), blocking).unwrap()
        };
        assert_eq!(test("echo first; echo second >&2; exit 1", true).as_deref(), Some("second"));
        assert_eq!(test("exit 7", false), None);
        assert_eq!(test("sleep 2", true).as_deref(), Some("hook timed out after 0.2s"));
        assert_eq!(test("sleep 0.4 & exit 0", true), None);
        let line =
            |cmd: &str| status_line(&Spec { command: cmd.into(), timeout: 1.0 }, &json!({"model":"m"}), d.path());
        assert_eq!(line("cat; echo more").as_deref(), Some("{\"model\": \"m\"}"));
        assert_eq!((line("echo no; exit 1"), line("echo; echo second")), (None, None));
    }
}
