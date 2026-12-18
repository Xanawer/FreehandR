//! Work the window starts and does not wait for: the program's own `login`, `logout` and `status`
//! commands, run as a child process in a thread.
//!
//! Running the command line keeps one implementation of sign-in. An API key is written to the
//! child's standard input (its `login` reads a line when stdin is not a terminal): it is never in a command line,
//! an environment variable or a log.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// What to show: the error output of a failure, otherwise what it printed.
    pub fn text(&self) -> String {
        let out = self.stdout.trim();
        let err = self.stderr.trim();
        match (self.ok, out.is_empty(), err.is_empty()) {
            (true, false, _) => out.to_string(),
            (_, _, false) => err.to_string(),
            _ => out.to_string(),
        }
    }
}

/// A child process of this program, running in a thread.
#[derive(Clone)]
pub struct Job {
    result: Arc<Mutex<Option<Output>>>,
}

impl Job {
    /// `freehand <args>`, with *input* on its standard input; *done* is called when it ends.
    pub fn run(args: &[&str], input: Option<String>, done: impl Fn() + Send + 'static) -> Job {
        let result = Arc::new(Mutex::new(None));
        let slot = result.clone();
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        std::thread::spawn(move || {
            let out = run_self(&args, input);
            *slot.lock().unwrap() = Some(out);
            done();
        });
        Job { result }
    }

    pub fn finished(&self) -> Option<Output> {
        self.result.lock().unwrap().clone()
    }
}

fn run_self(args: &[String], input: Option<String>) -> Output {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return Output { ok: false, stdout: String::new(), stderr: e.to_string() },
    };
    let child = Command::new(exe)
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return Output { ok: false, stdout: String::new(), stderr: e.to_string() },
    };
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        let _ = stdin.write_all(text.as_bytes());
        let _ = stdin.write_all(b"\n");
    }
    match child.wait_with_output() {
        Ok(o) => Output {
            ok: o.status.success(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        },
        Err(e) => Output { ok: false, stdout: String::new(), stderr: e.to_string() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_text_prefers_the_error_of_a_failure() {
        let fail = Output { ok: false, stdout: "partial".into(), stderr: "Not signed in.\n".into() };
        assert_eq!(fail.text(), "Not signed in.");
        let ok = Output { ok: true, stdout: "Signed in\n".into(), stderr: "note".into() };
        assert_eq!(ok.text(), "Signed in");
    }
}
