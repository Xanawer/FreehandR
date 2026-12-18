//! Private, user-operated terminals. Output stays in a bounded in-memory scrollback, separate from the agent.
use super::{workbench::problem, Error, Result};
use crate::util::{self, s};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::pty::{openpty, Winsize};
use rustix::io::{fcntl_setfd, FdFlags};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Terminals(Mutex<Vec<Arc<Terminal>>>);

struct Terminal {
    id: String,
    name: String,
    owner: String,
    cwd: PathBuf,
    started: f64,
    child: Mutex<Child>,
    master: Mutex<File>,
    scroll: Arc<Mutex<Scroll>>,
    stop: Arc<AtomicBool>,
    wake: Mutex<Option<io::PipeWriter>>,
    reader: Mutex<Option<thread::JoinHandle<()>>>,
}

struct Chunk {
    text: String,
    chars: usize,
}

#[derive(Default)]
struct Scroll {
    chunks: VecDeque<Chunk>,
    total_chars: usize,
    offset: usize,
    pending: Vec<u8>,
}

const MAX_SCROLL_CHARS: usize = 1_000_000;

impl Scroll {
    fn push_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        let chars = if s.is_ascii() { s.len() } else { s.chars().count() };
        if let Some(last) = self.chunks.back_mut().filter(|c| c.text.len() + s.len() <= 32 * 1024) {
            last.text.push_str(s);
            last.chars += chars;
        } else {
            self.chunks.push_back(Chunk { text: s.to_owned(), chars });
        }
        self.total_chars += chars;
    }

    fn trim(&mut self) {
        let mut cut = self.total_chars.saturating_sub(MAX_SCROLL_CHARS);
        if cut == 0 {
            return;
        }
        self.offset += cut;
        self.total_chars -= cut;
        while cut > 0 {
            let Some(front) = self.chunks.front_mut() else { break };
            if front.chars <= cut {
                cut -= front.chars;
                self.chunks.pop_front();
            } else {
                let byte = if front.text.is_ascii() {
                    cut
                } else {
                    front.text.char_indices().nth(cut).map_or(front.text.len(), |(i, _)| i)
                };
                front.text.drain(..byte);
                front.chars -= cut;
                cut = 0;
            }
        }
    }

    fn push(&mut self, bytes: &[u8], eof: bool) {
        if self.pending.is_empty() && !bytes.is_empty() {
            let mut rest = bytes;
            while !rest.is_empty() {
                match std::str::from_utf8(rest) {
                    Ok(s) => {
                        self.push_str(s);
                        rest = &[];
                    }
                    Err(e) => {
                        let good = e.valid_up_to();
                        if good > 0 {
                            self.push_str(std::str::from_utf8(&rest[..good]).unwrap());
                        }
                        rest = &rest[good..];
                        if e.error_len().is_none() && !eof {
                            self.pending.extend_from_slice(rest);
                            break;
                        }
                        self.push_str("\u{fffd}");
                        rest = &rest[e.error_len().unwrap_or(rest.len())..];
                    }
                }
            }
            self.trim();
            return;
        }
        self.pending.extend_from_slice(bytes);
        let mut consumed = 0;
        let len = self.pending.len();
        while consumed < len {
            let rest = &self.pending[consumed..];
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    let owned = s.to_owned();
                    consumed = len;
                    self.push_str(&owned);
                }
                Err(e) => {
                    let good = e.valid_up_to();
                    if good > 0 {
                        let owned = std::str::from_utf8(&rest[..good]).unwrap().to_owned();
                        self.push_str(&owned);
                        consumed += good;
                    }
                    if e.error_len().is_none() && !eof {
                        break;
                    }
                    self.push_str("\u{fffd}");
                    consumed += e.error_len().unwrap_or(len - consumed);
                }
            }
        }
        self.pending.drain(..consumed);
        self.trim();
    }

    fn since(&self, after: usize) -> String {
        let mut skip = after.saturating_sub(self.offset);
        if skip >= self.total_chars {
            return String::new();
        }
        let mut byte_cap = 0usize;
        let mut tmp_skip = skip;
        for c in &self.chunks {
            if tmp_skip >= c.chars {
                tmp_skip -= c.chars;
            } else {
                byte_cap += c.text.len();
                tmp_skip = 0;
            }
        }
        let mut out = String::with_capacity(byte_cap);
        for c in &self.chunks {
            if skip >= c.chars {
                skip -= c.chars;
                continue;
            }
            if skip == 0 {
                out.push_str(&c.text);
            } else {
                let byte = if c.text.is_ascii() {
                    skip
                } else {
                    c.text.char_indices().nth(skip).map_or(c.text.len(), |(i, _)| i)
                };
                out.push_str(&c.text[byte..]);
                skip = 0;
            }
        }
        out
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.total_chars
    }
}

fn read_output(mut file: File, wake: io::PipeReader, buffer: Arc<Mutex<Scroll>>, stop: Arc<AtomicBool>) {
    let mut bytes = [0; 16384];
    while !stop.load(Ordering::Acquire) {
        match file.read(&mut bytes) {
            Ok(0) => break,
            Ok(n) => buffer.lock().unwrap().push(&bytes[..n], false),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut fds =
                    [PollFd::new(file.as_fd(), PollFlags::POLLIN), PollFd::new(wake.as_fd(), PollFlags::POLLIN)];
                match poll(&mut fds, PollTimeout::NONE) {
                    Ok(_) => {
                        if fds[1].revents().is_some_and(|r| r.intersects(PollFlags::POLLIN | PollFlags::POLLHUP)) {
                            break;
                        }
                    }
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(_) => break,
                }
            }
            Err(_) => break,
        }
    }
    buffer.lock().unwrap().push(&[], true);
}

fn size(d: &Value) -> Winsize {
    let number = |key: &str, default| d[key].as_i64().or_else(|| s(d, key).parse().ok()).unwrap_or(default);
    Winsize {
        ws_row: number("rows", 30).clamp(2, 200) as u16,
        ws_col: number("cols", 100).clamp(10, 500) as u16,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

impl Terminal {
    fn start(cwd: &Path, owner: &str, name: &str) -> io::Result<Self> {
        let pair = openpty(&size(&Value::Null), None)?;
        fcntl_setfd(&pair.master, FdFlags::CLOEXEC)?;
        fcntl_setfd(&pair.slave, FdFlags::CLOEXEC)?;
        crate::platform::nonblocking(&pair.master)?;
        let master = File::from(pair.master);
        let slave = File::from(pair.slave);
        let file = master.try_clone()?;
        let (wake_rx, wake_tx) = io::pipe()?;
        let shell = std::env::var_os("SHELL").filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/bash".into());
        let mut cmd = Command::new(shell);
        // Desktop launchers can supply no locale. In the C locale Bash treats multibyte input as
        // readline meta keys. Respect any locale the person chose.
        if std::env::var_os("LANG").is_none() {
            cmd.env("LANG", if cfg!(target_os = "macos") { "en_US.UTF-8" } else { "C.UTF-8" });
        }
        cmd.arg("-i")
            .current_dir(cwd)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave);
        crate::platform::terminal_session(&mut cmd);
        let scroll: Arc<Mutex<Scroll>> = Arc::default();
        let stop: Arc<AtomicBool> = Arc::default();
        let (r_scroll, r_stop) = (scroll.clone(), stop.clone());
        let child = cmd.spawn()?;
        let reader = thread::Builder::new()
            .name("freehand-pty".into())
            .spawn(move || read_output(file, wake_rx, r_scroll, r_stop))?;
        Ok(Self {
            id: uuid::Uuid::new_v4().simple().to_string(),
            name: util::clip(name, 60),
            owner: owner.into(),
            cwd: cwd.to_path_buf(),
            started: util::now(),
            child: Mutex::new(child),
            master: Mutex::new(master),
            scroll,
            stop,
            wake: Mutex::new(Some(wake_tx)),
            reader: Mutex::new(Some(reader)),
        })
    }

    fn running(&self) -> bool {
        matches!(self.child.lock().unwrap().try_wait(), Ok(None))
    }

    fn read(&self, after: usize, include_output: bool) -> Value {
        let exit = self
            .child
            .lock()
            .unwrap()
            .try_wait()
            .ok()
            .flatten()
            .map(|s| s.code().unwrap_or_else(|| -s.signal().unwrap_or(1)));
        let buf = self.scroll.lock().unwrap();
        let text = if include_output { buf.since(after) } else { String::new() };
        json!({"id":self.id,"cwd":self.cwd,"owner":self.owner,"started":self.started,"name":self.name,
            "output":text,"reset":after<buf.offset,"cursor":buf.offset+buf.total_chars,"exit":exit})
    }

    fn write(&self, text: &str) -> Result<()> {
        if !self.running() {
            return Err(problem(400, "This terminal has exited. Start a new terminal."));
        }
        let mut data = text.as_bytes();
        if data.len() > 65536 {
            return Err(problem(400, "Terminal input is limited to 64 KB."));
        }
        let mut master = self.master.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !data.is_empty() {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err(problem(400, "Terminal input is blocked; only part of the paste may have been accepted."));
            };
            match master.write(data) {
                Ok(n) if n > 0 => data = &data[n..],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let ms = rem.as_millis().clamp(1, 200) as u16;
                    let mut fds = [PollFd::new(master.as_fd(), PollFlags::POLLOUT)];
                    let _ = poll(&mut fds, PollTimeout::from(ms));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                _ => return Err(problem(400, "This terminal has closed.")),
            }
        }
        Ok(())
    }

    fn resize(&self, d: &Value) -> Result<()> {
        if self.running() {
            let size = size(d);
            let size = rustix::termios::Winsize {
                ws_row: size.ws_row,
                ws_col: size.ws_col,
                ws_xpixel: size.ws_xpixel,
                ws_ypixel: size.ws_ypixel,
            };
            let master = self.master.lock().unwrap();
            rustix::termios::tcsetwinsize(&*master, size).map_err(io::Error::from)?;
        }
        Ok(())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock() {
            if matches!(child.try_wait(), Ok(None)) {
                // The shell is the leader of a private session, and hasn't been reaped.
                crate::platform::signal_group(&child, rustix::process::Signal::HUP);
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut wait_ms = 2u64;
                while matches!(child.try_wait(), Ok(None)) {
                    if Instant::now() >= deadline {
                        // The same process group is still owned by this live child.
                        crate::platform::signal_group(&child, rustix::process::Signal::KILL);
                        let _ = child.wait();
                        break;
                    }
                    thread::sleep(Duration::from_millis(wait_ms));
                    wait_ms = (wait_ms * 2).min(15);
                }
            }
        }
        self.stop.store(true, Ordering::Release);
        // Closing the wakeup pipe immediately unblocks the reader's poll() with zero latency.
        if let Ok(mut wake) = self.wake.lock() {
            wake.take();
        }
        if let Ok(mut reader) = self.reader.lock() {
            if let Some(handle) = reader.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Terminals {
    fn snapshot(&self) -> Vec<Arc<Terminal>> {
        self.0.lock().unwrap().clone()
    }
    pub fn active(&self) -> bool {
        self.snapshot().into_iter().any(|t| t.running())
    }
    pub fn owns(&self, sid: &str) -> bool {
        self.snapshot().into_iter().any(|t| t.owner == sid && t.running())
    }
    pub fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }
    pub fn close(&self) {
        let removed = std::mem::take(&mut *self.0.lock().unwrap());
        drop(removed);
    }
    pub fn movable(&self, cwd: &Path) -> Result<()> {
        if self.snapshot().into_iter().any(|t| t.cwd == cwd && t.running()) {
            return Err(problem(409, "Close terminals in this working folder before moving or removing it."));
        }
        Ok(())
    }
    pub fn list(&self, sid: &str, d: &Value) -> Value {
        let id = s(d, "id");
        let after = s(d, "after").parse().unwrap_or(0);
        let include_output = s(d, "meta") != "1";
        let items = self
            .snapshot()
            .into_iter()
            .filter_map(|t| (t.owner == sid && (id.is_empty() || id == t.id)).then(|| t.read(after, include_output)))
            .collect::<Vec<_>>();
        json!({"items":items})
    }

    pub fn action(&self, cwd: &Path, sid: &str, d: &Value) -> Result<Value> {
        let op = s(d, "action");
        if op == "start" {
            if self.0.lock().unwrap().len() >= 12 {
                return Err(problem(409, "Close a terminal before opening another (maximum 12)."));
            }
            if !d["command"].is_null() && !d["command"].as_str().is_some_and(|s| s.chars().count() <= 4000) {
                return Err(problem(400, "A script is one command line of up to 4000 characters."));
            }
            let term = Terminal::start(cwd, sid, s(d, "name"))
                .map_err(|_| Error::new(409, "Could not start the interactive shell."))?;
            let command = s(d, "command");
            if !command.is_empty() {
                term.write(&format!("{}\r", command.trim()))?;
            }
            let result = term.read(0, true);
            let mut terminals = self.0.lock().unwrap();
            if terminals.len() >= 12 {
                return Err(problem(409, "Close a terminal before opening another (maximum 12)."));
            }
            terminals.push(Arc::new(term));
            return Ok(result);
        }
        let target_id = s(d, "id");
        if op == "close" {
            let removed = {
                let mut terminals = self.0.lock().unwrap();
                let index = terminals
                    .iter()
                    .position(|t| t.id == target_id && t.owner == sid)
                    .ok_or_else(|| problem(404, "No such terminal in this session."))?;
                terminals.remove(index)
            };
            // Drop outside the list mutex so SIGHUP/SIGKILL teardown doesn't stall other terminals.
            drop(removed);
            return Ok(json!({"ok":true}));
        }
        let term = self
            .snapshot()
            .into_iter()
            .find(|t| t.id == target_id && t.owner == sid)
            .ok_or_else(|| problem(404, "No such terminal in this session."))?;
        match op {
            "input" => {
                term.write(d["text"].as_str().ok_or_else(|| problem(400, "Terminal input must be text."))?)?;
            }
            "resize" => term.resize(d)?,
            _ => return Err(problem(400, "Unknown terminal operation.")),
        }
        Ok(json!({"ok":true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminal_cursors_count_unicode_scalars_across_reads() {
        let mut buf = Scroll::default();
        buf.push(&[0xf0, 0x9f], false);
        buf.push(&[0xa6, 0x80, b'!', 0xff], false);
        assert_eq!(buf.since(0), "🦀!�");
        buf.push(&vec![b'x'; 1_000_001], false);
        assert_eq!((buf.offset, buf.len()), (4, 1_000_000));
        assert_eq!(buf.since(1_000_002), "xx");
    }
}
