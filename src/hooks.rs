//! Lifecycle commands come exclusively from the person's settings. Re-read them for each event.
//! Unnamed files keep hook output out of the terminal and avoid waiting for a descendant holding a pipe.
use crate::runtime::agent::Agent;
use crate::{pyjson, session, util};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const EVENTS: &[&str] = &["on_session_start", "pre_bash", "post_bash", "post_turn"];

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

fn execute(spec: Spec, body: &[u8], cwd: &Path, blocking: bool) -> io::Result<Option<String>> {
    let mut stdin = tempfile::tempfile()?;
    stdin.write_all(body)?;
    stdin.rewind()?;
    let (stdout_file, stderr_file) =
        if blocking { (Some(tempfile::tempfile()?), Some(tempfile::tempfile()?)) } else { (None, None) };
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
            return Ok(Some(format!("hook timed out after {}s", spec.timeout)));
        }
        std::thread::sleep(poll.min(limit - now));
        poll = (poll * 2).min(Duration::from_millis(10));
    };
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
    }
}
