//! Frame terminal reports before decoding ordinary input. Crossterm's Unix reader holds CSI ?
//! sequences until a keyboard-flags or device-attributes reply, swallowing following keystrokes.
//! Use the same key mapping with an incremental parser so reports can span reads and picker changes.
use super::{appearance, key_of, terminal, Event, Key};
use crate::theme;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use std::collections::VecDeque;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

fn sigwinch_rx() -> Option<&'static UnixStream> {
    static RX: OnceLock<Option<UnixStream>> = OnceLock::new();
    RX.get_or_init(|| {
        let (rx, tx) = UnixStream::pair().ok()?;
        rx.set_nonblocking(true).ok()?;
        tx.set_nonblocking(true).ok()?;
        signal_hook::low_level::pipe::register(signal_hook::consts::SIGWINCH, tx).ok()?;
        Some(rx)
    })
    .as_ref()
}

const ESC_DELAY: Duration = Duration::from_millis(30);
const RESIZE: Duration = Duration::from_millis(100);
const PASTE: &[u8] = b"\x1b[200~";
const OSC: &[u8] = b"\x1b]11;";

#[derive(Debug, PartialEq)]
enum Input {
    Key(Event),
    Mode(u8),
    Light(bool),
    Background(String),
    Da1,
    Ignore,
}

#[derive(Default)]
pub(super) struct Reader {
    bytes: VecDeque<u8>,
    partial: Vec<u8>,
    escape: Option<Instant>,
    size: Option<(u16, u16)>,
    resized: bool,
}

impl Reader {
    fn next(&mut self) -> Option<Input> {
        while let Some(b) = self.bytes.pop_front() {
            // Esc closes a picker. A following control key may already be waiting for the composer.
            if self.partial == b"\x1b" && b < 0x20 && !matches!(b, b'\r' | b'\n' | b'\t') {
                self.bytes.push_front(b);
                return Some(self.finish());
            }
            self.partial.push(b);
            let seq = &self.partial;
            if seq == b"\x1b" {
                self.escape = Some(Instant::now() + ESC_DELAY);
                continue;
            }
            if seq.starts_with(PASTE) {
                if seq.ends_with(b"\x1b[201~") {
                    return Some(self.finish());
                }
                continue;
            }
            if seq.starts_with(b"\x1b]") {
                if OSC.starts_with(seq) {
                    if seq.len() >= 3 {
                        self.escape = None;
                    }
                    continue;
                }
                if seq.starts_with(OSC) {
                    let payload = &seq[OSC.len()..];
                    if let Some(rgb) = payload.strip_suffix(b"\x07").or_else(|| payload.strip_suffix(b"\x1b\\")) {
                        let value = String::from_utf8_lossy(rgb).into_owned();
                        self.partial.clear();
                        return Some(Input::Background(value));
                    }
                    if seq.len() <= 256 {
                        continue;
                    }
                    self.partial.clear();
                    return Some(Input::Ignore);
                }
                // Alt-] followed by ordinary input.
                for byte in self.partial.drain(2..).rev() {
                    self.bytes.push_front(byte);
                }
                return Some(self.finish());
            }
            self.escape = None;
            if let Some(csi) = seq.strip_prefix(b"\x1b[?") {
                if !(0x40..=0x7e).contains(&b) && seq.len() < 256 {
                    continue;
                }
                let event = match csi {
                    b"997;1n" => Input::Light(false),
                    b"997;2n" => Input::Light(true),
                    _ if csi.ends_with(b"c") => Input::Da1,
                    _ => csi
                        .strip_prefix(b"2031;")
                        .and_then(|body| body.strip_suffix(b"$y"))
                        .and_then(|s| std::str::from_utf8(s).ok()?.parse::<u8>().ok())
                        .map_or(Input::Ignore, Input::Mode),
                };
                self.partial.clear();
                return Some(event);
            }
            if seq.len() > 256 {
                self.partial.clear();
                return Some(Input::Ignore);
            }
            if seq.starts_with(b"\x1b[") && matches!(b, b'M' | b'm') && seq.len() > 3 {
                // Mouse text protocols have 1-based coordinates. Reject an invalid zero before conversion.
                if !seq.starts_with(b"\x1b[M")
                    && seq[2..seq.len() - 1].split(|c| *c == b';').skip(1).any(|n| n.iter().all(|b| *b == b'0'))
                {
                    self.partial.clear();
                    return Some(Input::Ignore);
                }
            }
            match terminput::Event::parse_from(seq) {
                Ok(None) => continue,
                Ok(Some(event)) => {
                    self.partial.clear();
                    return Some(convert(event));
                }
                Err(_) => {
                    self.partial.clear();
                    return Some(Input::Ignore);
                }
            }
        }
        if self.escape.is_some_and(|end| Instant::now() >= end) {
            return Some(self.finish());
        }
        None
    }

    fn finish(&mut self) -> Input {
        self.escape = None;
        let event = terminput::Event::parse_from(&self.partial).ok().flatten();
        self.partial.clear();
        event.map_or(Input::Ignore, convert)
    }

    pub(super) fn key(
        &mut self,
        wait: Option<Duration>,
        shortcut: Option<super::ask::Shortcut>,
    ) -> io::Result<Option<Key>> {
        let end = wait.and_then(|w| Instant::now().checked_add(w));
        loop {
            if let Some(input) = self.next() {
                let redraw = match input {
                    Input::Key(Event::FocusGained) => {
                        appearance::refresh();
                        false
                    }
                    Input::Key(event) => {
                        if let Some(key) = shortcut.map_or_else(|| key_of(&event), |binding| binding.key(&event)) {
                            return Ok(Some(key));
                        }
                        false
                    }
                    Input::Mode(value) => {
                        appearance::mode(value);
                        false
                    }
                    Input::Light(light) => theme::scheme(light),
                    Input::Background(value) => theme::report(&value),
                    Input::Da1 | Input::Ignore => false,
                };
                if redraw {
                    return Ok(Some(Key::Redraw));
                }
                if end.is_some_and(|t| Instant::now() >= t) {
                    return Ok(None);
                }
                continue;
            }
            if self.size.is_none() || self.resized || sigwinch_rx().is_none() {
                self.resized = false;
                if let Ok(size) = terminal::size() {
                    if self.size.replace(size).is_some_and(|old| old != size) {
                        return Ok(Some(Key::Redraw));
                    }
                }
            }
            let now = Instant::now();
            let until = self.escape.into_iter().chain(end).min().map(|t| t.saturating_duration_since(now));
            let wait = if sigwinch_rx().is_some() { until } else { Some(until.map_or(RESIZE, |d| d.min(RESIZE))) };
            match self.fill(wait) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
            if end.is_some_and(|t| Instant::now() >= t) {
                return Ok(None);
            }
        }
    }

    /// Drain an already-buffered key from `self.bytes` without blocking or calling `poll()`.
    pub(super) fn try_key(&mut self, shortcut: Option<super::ask::Shortcut>) -> Option<Key> {
        while let Some(input) = self.next() {
            let redraw = match input {
                Input::Key(Event::FocusGained) => {
                    appearance::refresh();
                    false
                }
                Input::Key(event) => {
                    if let Some(key) = shortcut.map_or_else(|| key_of(&event), |binding| binding.key(&event)) {
                        return Some(key);
                    }
                    false
                }
                Input::Mode(value) => {
                    appearance::mode(value);
                    false
                }
                Input::Light(light) => theme::scheme(light),
                Input::Background(value) => theme::report(&value),
                Input::Da1 | Input::Ignore => false,
            };
            if redraw {
                return Some(Key::Redraw);
            }
        }
        None
    }

    /// Read only through the reply (and trailing DA1 sentinel), leaving any subsequent input for the shell.
    pub(super) fn background(&mut self, wait: Duration) -> io::Result<()> {
        let mut end = Instant::now() + wait;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            if !self.read(Some(left), &mut [0], false)? {
                break;
            }
            match self.next() {
                Some(Input::Background(value)) => {
                    theme::report(&value);
                    // Drain the companion DA1 sentinel briefly so it never leaks to the shell.
                    end = end.min(Instant::now() + Duration::from_millis(20));
                }
                Some(Input::Da1) | Some(Input::Key(_)) => break,
                _ => {}
            }
        }
        Ok(())
    }

    fn fill(&mut self, wait: Option<Duration>) -> io::Result<bool> {
        self.read(wait, &mut [0; 8192], true)
    }

    fn read(&mut self, wait: Option<Duration>, buf: &mut [u8], watch_resize: bool) -> io::Result<bool> {
        let stdin = io::stdin();
        let timeout = match wait {
            Some(d) => PollTimeout::from(d.as_millis().min(u16::MAX as u128) as u16),
            None => PollTimeout::NONE,
        };
        if let Some(rx) = watch_resize.then(sigwinch_rx).flatten() {
            let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN), PollFd::new(rx.as_fd(), PollFlags::POLLIN)];
            if poll(&mut fds, timeout)? == 0 {
                return Ok(false);
            }
            if fds[1].revents().is_some_and(|r| r.contains(PollFlags::POLLIN)) {
                let mut drain = [0u8; 64];
                while (&*rx).read(&mut drain).is_ok_and(|n| n > 0) {}
                self.resized = true;
                if !fds[0].revents().is_some_and(|r| r.intersects(PollFlags::POLLIN | PollFlags::POLLHUP)) {
                    return Ok(true);
                }
            }
        } else {
            let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
            if poll(&mut fds, timeout)? == 0 {
                return Ok(false);
            }
        }
        let n = nix::unistd::read(stdin, &mut *buf)?;
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        self.bytes.extend(&buf[..n]);
        Ok(true)
    }
}

fn convert(event: terminput::Event) -> Input {
    terminput_crossterm::to_crossterm(event).map_or(Input::Ignore, Input::Key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::event::MouseEventKind;

    fn events(data: &[u8], chunk: usize) -> Vec<Input> {
        let mut result = vec![];
        let mut reader = Reader::default();
        for part in data.chunks(chunk) {
            reader.bytes.extend(part);
            while let Some(event) = reader.next() {
                result.push(event);
            }
        }
        assert!(reader.partial.is_empty());
        result
    }

    #[test]
    fn reports_are_incremental_and_pasted_reports_are_text() {
        let reports = "\x1b[?2031;2$y\x1b[?997;1n\x1b]11;rgb:f/f/f\x07\x1b[?997;2n\x1b]11;rgb:00/00/00\x1b\\";
        let data = format!("{reports}\x1b[200~{reports}\x1b[201~");
        let expected = vec![
            Input::Mode(2),
            Input::Light(false),
            Input::Background("rgb:f/f/f".into()),
            Input::Light(true),
            Input::Background("rgb:00/00/00".into()),
            Input::Key(Event::Paste(reports.into())),
        ];
        for chunk in 1..=data.len() {
            assert_eq!(events(data.as_bytes(), chunk), expected);
        }
    }

    #[test]
    fn adjacent_unicode_mouse_keys_and_paste_survive_private_reports() {
        let data = "春\x1b[?997;9n!\x1b[1;3A\x1b[13;2u\x1b[D\x1b[<0;2;3M\x1b[200~a\r\nb\x1b[201~\x1bp";
        let keys = events(data.as_bytes(), 1)
            .into_iter()
            .filter_map(|e| match e {
                Input::Key(event) => key_of(&event),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(keys[..5], [Key::Char('春'), Key::Char('!'), Key::PreviousMessage, Key::NewLine, Key::Left]);
        assert!(matches!(keys[5], Key::Mouse(mouse)
            if matches!(mouse.kind, MouseEventKind::Down(_)) && mouse.column == 1 && mouse.row == 2));
        assert_eq!(keys[6..], [Key::Paste("a\nb".into()), Key::Model]);
    }

    #[test]
    fn escape_and_alt_bracket_stay_keys() {
        let mut reader = Reader::default();
        reader.bytes.extend(b"\x1b");
        assert!(reader.next().is_none());
        reader.escape = Some(Instant::now());
        assert!(matches!(reader.next(), Some(Input::Key(k)) if key_of(&k) == Some(Key::Esc)));
        let close = events(b"\x1b\x04", 1);
        assert!(matches!(&close[..], [Input::Key(a), Input::Key(b)]
            if key_of(a) == Some(Key::Esc) && key_of(b) == Some(Key::CtrlD)));
        let keys = events(b"\x1b]1hello", 1);
        assert_eq!(keys.len(), 7);
        assert!(matches!(&keys[0], Input::Key(k) if key_of(k) == Some(Key::Char(']'))));
        assert!(matches!(&keys[1], Input::Key(k) if key_of(k) == Some(Key::Char('1'))));
    }
}
