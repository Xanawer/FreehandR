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

    /// Return `(total_lines, last_keep_lines)` without materializing or scanning all 200k buffered chars.
    pub fn tail_lines(&self, keep: usize) -> (usize, Vec<String>) {
        let mut end = self.output.tail.len();
        let mut trimmed_nl = 0usize;
        while end > 0 && self.output.tail[end - 1] == '\n' {
            end -= 1;
            trimmed_nl += 1;
            if end > 0 && self.output.tail[end - 1] == '\r' {
                end -= 1;
            }
        }
        if end == 0 {
            return (0, vec![]);
        }
        let total = self.output.tail_newlines.saturating_sub(trimmed_nl) + 1;
        let mut seen = 0usize;
        let mut take_from = 0usize;
        if keep > 0 {
            for idx in (0..end).rev() {
                if self.output.tail[idx] == '\n' {
                    seen += 1;
                    if seen == keep {
                        take_from = idx + 1;
                        break;
                    }
                }
            }
        } else {
            return (total, vec![]);
        }
        let raw: String = self.output.tail.range(take_from..end).copied().collect();
        let lines = raw
            .split('\n')
            .map(|line| {
                if !line.contains('\r') {
                    line.to_owned()
                } else {
                    line.trim_end_matches('\r').rsplit('\r').next().unwrap_or("").to_owned()
                }
            })
            .collect();
        (total, lines)
    }

    pub fn pipe_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&self.pipe)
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
    tail_newlines: usize,
    count: usize,
    limit: usize,
    pending: Vec<u8>,
}

impl Output {
    fn new(limit: usize) -> Self {
        Self { head: String::new(), tail: VecDeque::new(), tail_newlines: 0, count: 0, limit, pending: vec![] }
    }

    fn push(&mut self, bytes: &[u8]) {
        let max = 200_000.max(self.limit.div_ceil(2));
        let half = self.limit / 2;
        if self.pending.is_empty() {
            let mut start = 0;
            while start < bytes.len() {
                let (valid, invalid) = match std::str::from_utf8(&bytes[start..]) {
                    Ok(s) => (s, None),
                    Err(e) => (std::str::from_utf8(&bytes[start..start + e.valid_up_to()]).unwrap(), e.error_len()),
                };
                start += valid.len() + invalid.unwrap_or(0);
                push_chars(
                    &mut self.head,
                    &mut self.tail,
                    &mut self.tail_newlines,
                    &mut self.count,
                    valid,
                    invalid.is_some(),
                    half,
                    max,
                );
                if invalid.is_none() {
                    break;
                }
            }
            if start < bytes.len() {
                self.pending.extend_from_slice(&bytes[start..]);
            }
            return;
        }
        self.pending.extend_from_slice(bytes);
        let mut start = 0;
        while start < self.pending.len() {
            let (valid, invalid) = match std::str::from_utf8(&self.pending[start..]) {
                Ok(s) => (s, None),
                Err(e) => (std::str::from_utf8(&self.pending[start..start + e.valid_up_to()]).unwrap(), e.error_len()),
            };
            start += valid.len() + invalid.unwrap_or(0);
            push_chars(
                &mut self.head,
                &mut self.tail,
                &mut self.tail_newlines,
                &mut self.count,
                valid,
                invalid.is_some(),
                half,
                max,
            );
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

#[allow(clippy::too_many_arguments)]
fn push_chars(
    head: &mut String,
    tail: &mut VecDeque<char>,
    tail_newlines: &mut usize,
    count: &mut usize,
    valid: &str,
    replacement: bool,
    half: usize,
    max: usize,
) {
    for c in valid.chars().chain(replacement.then_some('\u{fffd}')) {
        if *count < half {
            head.push(c);
        }
        if tail.len() == max && tail.pop_front() == Some('\n') {
            *tail_newlines -= 1;
        }
        if c == '\n' {
            *tail_newlines += 1;
        }
        tail.push_back(c);
        *count += 1;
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

    #[test]
    fn tail_newlines_counter_stays_exact_across_eviction() {
        let mut out = Output::new(64);
        let mut blob = String::new();
        for i in 0..25_000 {
            blob.push_str(&format!("line-{i:05}\n"));
        }
        for chunk in blob.as_bytes().chunks(4096) {
            out.push(chunk);
        }
        let expected = out.tail.iter().filter(|&&c| c == '\n').count();
        assert_eq!(out.tail_newlines, expected);
    }
}
