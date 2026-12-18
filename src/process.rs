//! Short-lived helpers (Git, clipboard tools, hooks). Drain both pipes while the child is running and bound the
//! wait even if a descendant inherits a pipe. Never hand the interactive terminal to one of these commands.

use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn drain_pipe(pipe: &mut impl Read, buf: &mut Vec<u8>, limit: usize, scratch: &mut [u8]) -> io::Result<bool> {
    loop {
        match pipe.read(scratch) {
            Ok(0) => return Ok(true),
            Ok(n) => {
                if buf.len() < limit {
                    let take = n.min(limit - buf.len());
                    buf.extend_from_slice(&scratch[..take]);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

pub fn capture(cmd: &mut Command, input: &[u8], timeout: Duration, limit: usize) -> io::Result<Output> {
    let mut child = cmd
        .process_group(0)
        .stdin(if input.is_empty() { Stdio::null() } else { Stdio::piped() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    if let Some(p) = &stdin {
        crate::platform::nonblocking(p)?;
    }
    if let Some(p) = &stdout {
        crate::platform::nonblocking(p)?;
    }
    if let Some(p) = &stderr {
        crate::platform::nonblocking(p)?;
    }

    let end = Instant::now() + timeout;
    let timed_out = || io::Error::new(io::ErrorKind::TimedOut, "command timed out");
    let kill_and_reap = |child: &mut std::process::Child| {
        // The child is a new process group leader and has not been reaped.
        crate::platform::signal_group(child, rustix::process::Signal::KILL);
        let _ = child.wait();
    };

    let mut in_pos = 0usize;
    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    let err_limit = limit.min(1024 * 1024);
    let mut scratch = [0u8; 8192];

    while stdin.is_some() || stdout.is_some() || stderr.is_some() {
        let now = Instant::now();
        if now >= end {
            kill_and_reap(&mut child);
            return Err(timed_out());
        }
        let rem_ms = (end - now).as_millis().clamp(1, u16::MAX as u128) as u16;
        let (mut in_ready, mut out_ready, mut err_ready) = (false, false, false);
        {
            let seed = stdin
                .as_ref()
                .map(|p| PollFd::new(p.as_fd(), PollFlags::POLLOUT))
                .or_else(|| stdout.as_ref().map(|p| PollFd::new(p.as_fd(), PollFlags::POLLIN)))
                .or_else(|| stderr.as_ref().map(|p| PollFd::new(p.as_fd(), PollFlags::POLLIN)))
                .unwrap();
            let mut fds = [seed.clone(), seed.clone(), seed];
            let mut tags = [0u8; 3];
            let mut count = 0usize;
            if let Some(p) = &stdin {
                tags[count] = 0;
                fds[count] = PollFd::new(p.as_fd(), PollFlags::POLLOUT);
                count += 1;
            }
            if let Some(p) = &stdout {
                tags[count] = 1;
                fds[count] = PollFd::new(p.as_fd(), PollFlags::POLLIN);
                count += 1;
            }
            if let Some(p) = &stderr {
                tags[count] = 2;
                fds[count] = PollFd::new(p.as_fd(), PollFlags::POLLIN);
                count += 1;
            }
            match poll(&mut fds[..count], PollTimeout::from(rem_ms)) {
                Ok(0) => continue,
                Ok(_) => {
                    for (idx, pfd) in fds[..count].iter().enumerate() {
                        if pfd.revents().is_some_and(|r| !r.is_empty()) {
                            match tags[idx] {
                                0 => in_ready = true,
                                1 => out_ready = true,
                                _ => err_ready = true,
                            }
                        }
                    }
                }
                Err(nix::errno::Errno::EINTR) => continue,
                Err(e) => {
                    kill_and_reap(&mut child);
                    return Err(e.into());
                }
            }
        }
        if in_ready {
            if let Some(p) = stdin.as_mut() {
                loop {
                    if in_pos >= input.len() {
                        stdin = None;
                        break;
                    }
                    match p.write(&input[in_pos..]) {
                        Ok(0) => {
                            stdin = None;
                            break;
                        }
                        Ok(n) => in_pos += n,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            stdin = None;
                            break;
                        }
                    }
                }
            }
        }
        if out_ready {
            if let Some(p) = stdout.as_mut() {
                if drain_pipe(p, &mut out_buf, limit, &mut scratch)? {
                    stdout = None;
                }
            }
        }
        if err_ready {
            if let Some(p) = stderr.as_mut() {
                if drain_pipe(p, &mut err_buf, err_limit, &mut scratch)? {
                    stderr = None;
                }
            }
        }
    }

    let mut wait = Duration::from_micros(200);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let now = Instant::now();
        if now >= end {
            kill_and_reap(&mut child);
            return Err(timed_out());
        }
        std::thread::sleep(wait.min(end - now));
        wait = (wait * 2).min(Duration::from_millis(5));
    };
    Ok(Output { status, stdout: out_buf, stderr: err_buf })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipes_are_bounded_and_a_stalled_helper_exits() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "cat; echo error >&2"]);
        let out = capture(&mut cmd, &[b'x'; 100_000], Duration::from_secs(3), 7).unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"xxxxxxx");
        assert_eq!(out.stderr, b"error\n");
        let err = capture(Command::new("sleep").arg("30"), b"", Duration::from_millis(100), 10).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }
}
