//! OSC 11 and DEC mode 2031 share the same input stream as the keyboard. Only undo a mode change
//! made by this application. A mode already enabled by the terminal must stay enabled on exit.
use super::{reader::Reader, Key};
use crate::theme;
use std::cell::RefCell;
use std::io::{self, IsTerminal, Write};
use std::time::Duration;

thread_local! {
    static INPUT: RefCell<Reader> = RefCell::default();
    static MONITOR: RefCell<Monitor> = RefCell::default();
}

#[derive(Default)]
struct Monitor {
    auto: bool,
    original: Option<u8>,
    owns: bool,
}

impl Monitor {
    fn configure(&mut self, auto: bool, out: &mut impl Write) -> io::Result<()> {
        if self.auto == auto {
            return Ok(());
        }
        self.auto = auto;
        if auto {
            if self.original.is_none() {
                out.write_all(b"\x1b[?2031$p")?;
            } else {
                self.subscribe(out)?;
            }
        } else if self.owns {
            out.write_all(b"\x1b[?2031l")?;
            self.owns = false;
        }
        Ok(())
    }

    fn subscribe(&mut self, out: &mut impl Write) -> io::Result<()> {
        if !self.auto || !matches!(self.original, Some(1..=3)) {
            return Ok(());
        }
        if self.original == Some(2) && !self.owns {
            out.write_all(b"\x1b[?2031h")?;
            self.owns = true;
        }
        out.write_all(b"\x1b[?996n")
    }

    fn mode(&mut self, mode: u8, out: &mut impl Write) -> io::Result<()> {
        if self.original.is_none() {
            self.original = Some(mode);
            self.subscribe(out)?;
        }
        Ok(())
    }
}

const BACKGROUND: &[u8] = b"\x1b]11;?\x1b\\";
// Pair OSC 11 with a Primary Device Attributes (DA1) sentinel so terminals that ignore OSC 11 reply
// to DA1 in ~1ms instead of stalling headless startup for the full 200ms timeout.
const HEADLESS_BACKGROUND: &[u8] = b"\x1b]11;?\x1b\\\x1b[c";

/// A non-interactive turn has no keyboard loop. Ask once before it starts, without subscribing to reports.
pub(crate) fn headless() -> io::Result<()> {
    use nix::sys::termios::{tcgetattr, tcsetattr, LocalFlags, SetArg, SpecialCharacterIndices, Termios};
    if !theme::auto()
        || !io::stdin().is_terminal()
        || !io::stdout().is_terminal()
        || std::env::var("TERM").is_ok_and(|t| matches!(t.as_str(), "dumb" | "linux"))
    {
        return Ok(());
    }
    struct Restore(Termios);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = tcsetattr(io::stdin(), SetArg::TCSADRAIN, &self.0);
        }
    }
    let old = Restore(tcgetattr(io::stdin())?);
    let mut mode = old.0.clone();
    mode.local_flags.remove(LocalFlags::ECHO | LocalFlags::ICANON);
    mode.control_chars[SpecialCharacterIndices::VMIN as usize] = 1;
    mode.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
    tcsetattr(io::stdin(), SetArg::TCSANOW, &mode)?;
    let mut out = io::stdout().lock();
    out.write_all(HEADLESS_BACKGROUND)?;
    out.flush()?;
    Reader::default().background(Duration::from_millis(200))
}

pub fn refresh() {
    let mut out = io::stdout().lock();
    let auto = theme::auto();
    let _ = MONITOR.with_borrow_mut(|m| m.configure(auto, &mut out));
    if auto {
        let _ = out.write_all(BACKGROUND);
    }
    let _ = out.flush();
}

pub(super) fn mode(value: u8) {
    let mut out = io::stdout().lock();
    let _ = MONITOR.with_borrow_mut(|m| m.mode(value, &mut out));
    let _ = out.flush();
}

pub(super) fn close() {
    let mut out = io::stdout().lock();
    let _ = MONITOR.take().configure(false, &mut out);
    let _ = out.flush();
}

pub fn key(wait: Option<Duration>) -> io::Result<Option<Key>> {
    input_key(wait, None)
}

pub(super) fn input_key(wait: Option<Duration>, shortcut: Option<super::ask::Shortcut>) -> io::Result<Option<Key>> {
    INPUT.with_borrow_mut(|reader| reader.key(wait, shortcut))
}

/// Drain an already-buffered key without blocking or issuing a `poll()` syscall.
pub fn try_key() -> Option<Key> {
    try_input_key(None)
}

pub(super) fn try_input_key(shortcut: Option<super::ask::Shortcut>) -> Option<Key> {
    INPUT.with_borrow_mut(|reader| reader.try_key(shortcut))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscribe_only_where_supported_and_restore_only_what_we_changed() {
        for mode in [0, 1, 2, 3, 4, 9] {
            let mut monitor = Monitor::default();
            let mut out = vec![];
            monitor.configure(true, &mut out).unwrap();
            assert_eq!(out, b"\x1b[?2031$p");
            for _ in 0..2 {
                out.clear();
                monitor.configure(true, &mut out).unwrap();
                monitor.mode(mode, &mut out).unwrap();
                monitor.mode(1, &mut out).unwrap();
                monitor.configure(false, &mut out).unwrap();
                monitor.configure(false, &mut out).unwrap();
                let expected = match mode {
                    2 => "\x1b[?2031h\x1b[?996n\x1b[?2031l",
                    1 | 3 => "\x1b[?996n",
                    _ => "",
                };
                assert_eq!(out, expected.as_bytes());
            }
        }
    }

    #[test]
    fn late_reports_wait_until_auto_is_selected_again() {
        let mut monitor = Monitor::default();
        let mut out = vec![];
        monitor.configure(true, &mut out).unwrap();
        monitor.configure(false, &mut out).unwrap();
        monitor.mode(2, &mut out).unwrap();
        assert_eq!(out, b"\x1b[?2031$p");
        monitor.configure(true, &mut out).unwrap();
        assert!(out.ends_with(b"\x1b[?2031h\x1b[?996n"));
    }
}
