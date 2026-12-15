//! A shell command typed by the user. Keep both streams on one pipe so that the order is preserved. The
//! foreground reader also handles screen keys, including Esc, even if a descendant kept the pipe open.
use std::collections::VecDeque;
use std::io::{self, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

pub struct Shell {
    child: Child,
    pipe: io::PipeReader,
    output: Output,
    eof: bool,
    done: bool,
}

impl Shell {
    pub fn start(command: &str, dir: &Path, limit: usize) -> io::Result<Self> {
        let (pipe, writer) = io::pipe()?;
        crate::platform::nonblocking(&pipe)?;
        let mut cmd = Command::new("bash");
        cmd.args(["-lc", command]).current_dir(dir).stdin(Stdio::null()).stderr(writer.try_clone()?).stdout(writer);
        crate::platform::new_session(&mut cmd);
        let child = cmd.spawn()?;
        Ok(Self { child, pipe, output: Output::new(limit), eof: false, done: false })
    }

    /// Read in short bursts. Even 'yes' should leave time to read Esc and repaint.
    pub fn poll(&mut self) -> io::Result<Option<(i32, String)>> {
        let mut buf = [0u8; 65536];
        for _ in 0..16 {
            if self.eof {
                break;
            }
            match self.pipe.read(&mut buf) {
                Ok(0) => self.eof = true,
                Ok(n) => self.output.push(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if self.eof {
            if let Some(status) = self.child.try_wait()? {
                self.done = true;
                return Ok(Some((status.code().unwrap_or_else(|| -status.signal().unwrap_or(1)), self.output.text())));
            }
        }
        Ok(None)
    }

    pub fn tail(&self) -> String {
        let mut raw = String::with_capacity(self.output.tail.len());
        raw.extend(self.output.tail.iter());
        if !raw.contains('\r') {
            return raw;
        }
        raw.replace("\r\n", "\n")
            .split('\n')
            .map(|line| line.trim_end_matches('\r').rsplit('\r').next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        if !self.done {
            // A new session was created in pre_exec. Keep the leader unreaped until both signals are
            // sent so its process group ID cannot be reused between them.
            crate::platform::signal_group(&self.child, rustix::process::Signal::TERM);
            let stop = std::time::Instant::now() + Duration::from_millis(80);
            let mut step = Duration::from_millis(1);
            loop {
                if self.child.try_wait().ok().flatten().is_some() {
                    return;
                }
                let now = std::time::Instant::now();
                if now >= stop {
                    break;
                }
                std::thread::sleep(step.min(stop - now));
                step = (step * 2).min(Duration::from_millis(10));
            }
            crate::platform::signal_group(&self.child, rustix::process::Signal::KILL);
            let _ = self.child.wait();
        }
    }
}

/// The first and last characters, as in truncate_middle. Keep an additional tail for the live view and at most
/// one incomplete UTF-8 codepoint between reads. A large command must not fill the application's memory.
struct Output {
    head: String,
    tail: VecDeque<char>,
    count: usize,
    limit: usize,
    pending: Vec<u8>,
}

impl Output {
    fn new(limit: usize) -> Self {
        Self { head: String::new(), tail: VecDeque::new(), count: 0, limit, pending: vec![] }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        let mut start = 0;
        let max = 200_000.max(self.limit.div_ceil(2));
        while start < self.pending.len() {
            let (valid, invalid) = match std::str::from_utf8(&self.pending[start..]) {
                Ok(s) => (s, None),
                Err(e) => (std::str::from_utf8(&self.pending[start..start + e.valid_up_to()]).unwrap(), e.error_len()),
            };
            start += valid.len() + invalid.unwrap_or(0);
            for c in valid.chars().chain(invalid.map(|_| '\u{fffd}')) {
                if self.count < self.limit / 2 {
                    self.head.push(c);
                }
                if self.tail.len() == max {
                    self.tail.pop_front();
                }
                self.tail.push_back(c);
                self.count += 1;
            }
            if invalid.is_none() {
                break;
            }
        }
        self.pending.drain(..start);
    }

    fn text(&mut self) -> String {
        if !self.pending.is_empty() {
            self.pending.clear();
            self.push("\u{fffd}".as_bytes());
        }
        let removed = self.count.saturating_sub(self.limit);
        let last = self.count.saturating_sub(self.limit / 2).min(self.limit.div_ceil(2));
        let mut text = std::mem::take(&mut self.head);
        if removed > 0 {
            text.push_str(&format!("\n…[{removed} chars truncated]…\n"));
        }
        text.extend(self.tail.iter().skip(self.tail.len() - last));
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn byte_chunks_match_truncate_middle_even_across_split_characters() {
        for max in [1, 5, 6, 40] {
            let mut output = Output::new(max);
            let text = "a界🙂🏎b\nšëcdef世界";
            for part in text.as_bytes().chunks(2) {
                output.push(part);
            }
            assert_eq!(output.text(), crate::runtime::agent::truncate_middle(text, max, None));
        }
    }

    #[test]
    fn combined_stdout_and_stderr_have_one_order_and_carriage_returns_redraw_the_tail() {
        let dir = tempfile::tempdir().unwrap();
        let mut command =
            Shell::start("printf 'a\\nb\\r'; printf 'c\\n' >&2; printf 'd'; exit 7", dir.path(), 32).unwrap();
        loop {
            if let Some((code, body)) = command.poll().unwrap() {
                assert_eq!(code, 7);
                assert_eq!(body, "a\nb\rc\nd");
                assert_eq!(command.tail(), "a\nc\nd");
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
