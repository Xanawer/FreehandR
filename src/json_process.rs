//! Bounded JSON lines over a private child process. The writer, reader and shutdown all remain
//! interruptible even if a child stops consuming input, floods the pipe or leaves it open in a descendant.
use crate::{pyjson, util};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, Instant};

const LIMIT: usize = 64 * 1024 * 1024;
type Result<T> = std::result::Result<T, String>;

pub(crate) fn left(end: Instant, timeout: Duration, cancel: &AtomicBool) -> Result<Duration> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    end.checked_duration_since(Instant::now())
        .ok_or_else(|| format!("no answer from the server in {} seconds", timeout.as_secs_f64()))
}

pub(crate) struct Process {
    child: Child,
    own_group: bool,
    stdin: Option<ChildStdin>,
    inbox: mpsc::Receiver<Value>,
    tail: Arc<Mutex<String>>,
    broken: bool,
}

fn drain_errors(mut stream: impl Read, tail: Arc<Mutex<String>>, secrets: Vec<String>) {
    let secrets: Vec<String> = secrets.into_iter().filter(|s| !s.is_empty()).collect();
    let mut buf = [0; 4096];
    while let Ok(n) = stream.read(&mut buf) {
        if n == 0 {
            break;
        }
        let chunk = String::from_utf8_lossy(&buf[..n]);
        let mut text = tail.lock().unwrap();
        text.push_str(&chunk);
        for value in &secrets {
            if text.contains(value) {
                *text = text.replace(value, "[redacted]");
            }
        }
        if text.len() > 8000 {
            let start = text.ceil_char_boundary(text.len() - 8000);
            text.drain(..start);
        }
    }
}

impl Process {
    pub(crate) fn start(cmd: &mut Command, own_group: bool, secrets: Option<Vec<String>>) -> Result<Self> {
        Self::spawn(cmd, own_group, secrets, false)
    }

    /// A private protocol without any diagnostic lines. Malformed replies terminate the stream.
    pub(crate) fn strict(cmd: &mut Command) -> Result<Self> {
        Self::spawn(cmd, true, None, true)
    }

    fn spawn(cmd: &mut Command, own_group: bool, secrets: Option<Vec<String>>, strict: bool) -> Result<Self> {
        if own_group {
            cmd.process_group(0);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if secrets.is_some() { Stdio::piped() } else { Stdio::null() })
            .spawn()
            .map_err(|e| format!("could not start {} ({e})", cmd.get_program().to_string_lossy()))?;
        let stdin = child.stdin.take().unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let err = child.stderr.take();
        let tail = Arc::new(Mutex::new(String::new()));
        let (tx, inbox) = mpsc::sync_channel(32);
        let p = Self { child, own_group, stdin: Some(stdin), inbox, tail: tail.clone(), broken: false };
        crate::platform::nonblocking(p.stdin.as_ref().unwrap()).map_err(|e| e.to_string())?;
        if let (Some(err), Some(secrets)) = (err, secrets) {
            std::thread::spawn(move || drain_errors(err, tail, secrets));
        }
        std::thread::spawn(move || {
            let mut line = Vec::new();
            loop {
                line.clear();
                let Ok(n) = reader.by_ref().take(LIMIT as u64 + 1).read_until(b'\n', &mut line) else { break };
                if n == 0 || n > LIMIT {
                    break;
                }
                if let Ok(msg @ Value::Object(_)) = serde_json::from_slice(&line) {
                    if tx.send(msg).is_err() {
                        break;
                    }
                } else if strict {
                    let _ = tx.send(Value::Null);
                    break;
                }
            }
        });
        Ok(p)
    }

    fn said(&self) -> String {
        let tail = self.tail.lock().unwrap();
        let text = util::clean(tail.trim());
        if text.is_empty() {
            String::new()
        } else {
            format!("; it said:\n{}", &text[text.ceil_char_boundary(text.len().saturating_sub(2000))..])
        }
    }

    pub(crate) fn alive(&mut self) -> bool {
        !self.broken && self.child.try_wait().ok().flatten().is_none()
    }

    pub(crate) fn send(&mut self, message: &Value, end: Instant, t: Duration, cancel: &AtomicBool) -> Result<()> {
        let body = pyjson::to_string_with_newline(message, pyjson::DEFAULT);
        let mut left_bytes = body.as_bytes();
        while !left_bytes.is_empty() {
            let wait = left(end, t, cancel)?;
            let stdin = self.stdin.as_mut().unwrap();
            match stdin.write(left_bytes) {
                Ok(n) if n > 0 => left_bytes = &left_bytes[n..],
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let ms = wait.min(Duration::from_millis(50)).as_millis().clamp(1, u16::MAX as u128) as u16;
                    let _ = poll(&mut [PollFd::new(stdin.as_fd(), PollFlags::POLLOUT)], PollTimeout::from(ms));
                }
                _ => {
                    self.broken = true;
                    return Err(format!("the server stopped{}", self.said()));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn receive(&mut self, end: Instant, t: Duration, cancel: &AtomicBool) -> Result<Value> {
        loop {
            let wait = left(end, t, cancel)?;
            match self.inbox.recv_timeout(wait.min(Duration::from_millis(50))) {
                Ok(m) => return Ok(m),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.broken = true;
                    let stop = Instant::now() + wait.min(Duration::from_millis(100));
                    let mut step = Duration::from_micros(200);
                    loop {
                        if let Ok(Some(status)) = self.child.try_wait() {
                            let code = status.code().map_or_else(|| status.to_string(), |n| n.to_string());
                            return Err(format!("the server stopped (exit status {code}){}", self.said()));
                        }
                        let now = Instant::now();
                        if now >= stop {
                            return Err(format!("the server closed its output before replying{}", self.said()));
                        }
                        std::thread::sleep(step.min(stop - now));
                        step = (step * 2).min(Duration::from_millis(5));
                    }
                }
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.stdin.take();
        let stop = Instant::now() + Duration::from_millis(100);
        let mut step = Duration::from_micros(200);
        while let Ok(None) = self.child.try_wait() {
            let now = Instant::now();
            if now >= stop {
                // Only signal the process group this transport created, while its leader is unreaped.
                if self.own_group {
                    crate::platform::signal_group(&self.child, rustix::process::Signal::KILL);
                } else {
                    let _ = self.child.kill();
                }
                let _ = self.child.wait();
                break;
            }
            std::thread::sleep(step.min(stop - now));
            step = (step * 2).min(Duration::from_millis(5));
        }
    }
}
