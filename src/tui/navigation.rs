//! Navigation does not take ownership of a draft, even when search is open during a running turn.

use super::{paint, width_of, Input, Key, ScreenLog};
use base64::Engine;
use crossterm::event::{MouseButton, MouseEventKind};
use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(super) struct Find {
    editor: Input,
    moving: bool,
    found: (usize, usize),
}

impl Find {
    pub(super) fn count(&self) -> String {
        let (which, count) = self.found;
        if self.editor.text.is_empty() {
            "type to search".into()
        } else if count == 0 {
            "no match".into()
        } else {
            format!("{which} of {count}")
        }
    }

    pub(super) fn row(&self, width: usize) -> (String, usize) {
        let prefix = paint("36;1", "⌕ ") + &paint("2", "search: ");
        let mut before = &self.editor.text[..self.editor.at];
        let mut len = width_of(before);
        while !before.is_empty() && len + 10 >= width {
            let c = before.chars().next().unwrap();
            len = len.saturating_sub(crate::rich::char_cells(c));
            before = &before[c.len_utf8()..];
        }
        (prefix + before + &self.editor.text[self.editor.at..], 10 + len)
    }
}

impl Input {
    /// Return true if the key was handled here. The main input and any pending interruption stay untouched.
    pub fn navigate(&mut self, key: &Key, log: &ScreenLog, now: Instant) -> bool {
        match key {
            Key::Expand => {
                let msg = if log.toggle_commands() {
                    "Showing every command and its output · ctrl+o to fold"
                } else {
                    "Commands folded · ctrl+o to show them"
                };
                self.flash(msg, Duration::from_secs(4), now);
                return true;
            }
            Key::Mouse(mouse) => {
                let (row, col) = (mouse.row as usize, mouse.column as usize);
                match mouse.kind {
                    MouseEventKind::ScrollUp => log.scroll(3),
                    MouseEventKind::ScrollDown => log.scroll(-3),
                    MouseEventKind::Down(MouseButton::Left) => log.press(row, col, now),
                    MouseEventKind::Drag(MouseButton::Left) => log.drag(row, col),
                    MouseEventKind::Up(MouseButton::Left) => {
                        let target = log.clicked_link(row, col);
                        let text = log.release();
                        if let Some(url) = target {
                            if !open_web(&url) {
                                self.flash(&url, Duration::from_secs(5), now);
                            }
                        } else if !text.is_empty() {
                            copy(&text);
                            self.flash("Copied", Duration::from_secs(2), now);
                        }
                    }
                    _ => {}
                }
                return true;
            }
            Key::PageUp | Key::PageDown if !self.help => {
                log.page(*key == Key::PageUp);
                return true;
            }
            Key::End if log.bottom() => return true,
            Key::PreviousMessage | Key::NextMessage => {
                let earlier = *key == Key::PreviousMessage;
                if !log.to_message(earlier) && earlier {
                    self.flash("No earlier message of yours", Duration::from_millis(1500), now);
                }
                return true;
            }
            Key::Find if self.find.is_none() => {
                self.help = false;
                self.flash = None;
                self.find = Some(Box::new(Find { editor: Input::new(vec![]), moving: false, found: (0, 0) }));
                return true;
            }
            Key::Redraw => return false,
            _ => {}
        }
        let Some(find) = self.find.as_mut() else { return false };
        let step = match key {
            Key::Esc | Key::CtrlC => {
                self.find = None;
                log.end_search();
                return true;
            }
            Key::Find | Key::Enter | Key::Up => -1,
            Key::Down => 1,
            Key::Char('n') if find.moving => -1,
            Key::Char('N') if find.moving => 1,
            Key::Char(c) => {
                find.editor.insert(&c.to_string());
                0
            }
            Key::Paste(text) => {
                find.editor.insert(&text.replace('\n', " "));
                0
            }
            Key::NewLine | Key::Model => return true,
            _ => {
                let text = find.editor.text.clone();
                find.editor.edit(key.clone(), now);
                if text == find.editor.text {
                    return true;
                }
                0
            }
        };
        find.moving = step != 0;
        find.found = log.search(&find.editor.text, step);
        true
    }
}

fn open_web(url: &str) -> bool {
    let env = |name| std::env::var_os(name).is_some_and(|s| !s.is_empty());
    if !crate::markdown::web_link(url) || env("SSH_TTY") || env("SSH_CONNECTION") {
        return false;
    }
    let program = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else if env("DISPLAY") || env("WAYLAND_DISPLAY") {
        "xdg-open"
    } else {
        return false;
    };
    let Ok(mut child) =
        Command::new(program).arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    else {
        return false;
    };
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    true
}

pub fn copy(text: &str) {
    if std::env::var_os("SSH_CONNECTION").is_none() {
        for cmd in [&["pbcopy"][..], &["wl-copy"], &["xclip", "-selection", "clipboard"]] {
            let Ok(mut child) = Command::new(cmd[0])
                .args(&cmd[1..])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            let mut stdin = child.stdin.take().unwrap();
            let bytes = text.as_bytes().to_vec();
            let sent = std::thread::spawn(move || stdin.write_all(&bytes));
            let until = Instant::now() + Duration::from_secs(2);
            while Instant::now() < until {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        if status.success() && sent.join().is_ok_and(|r| r.is_ok()) {
                            return;
                        }
                        break;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
    }
    // A remote terminal owns the clipboard. OSC 52 accepts base64, never literal bytes from the conversation.
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = io::stdout().lock();
    let _ = write!(out, "\x1b]52;c;{encoded}\x07");
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_keeps_the_draft_and_consumes_escape_while_the_turn_is_busy() {
        let log = ScreenLog::default();
        log.write("needle n\nneedle\n");
        log.view(2);
        let mut i = Input::new(vec![]);
        i.busy = true;
        i.put("a draft");
        let now = Instant::now();
        for k in [Key::Find, Key::Char('n'), Key::Char('e'), Key::Enter] {
            assert!(i.navigate(&k, &log, now));
        }
        assert!(i.find.as_ref().unwrap().count().contains("1 of 2"));
        assert!(i.navigate(&Key::Char('N'), &log, now));
        assert!(i.find.as_ref().unwrap().count().contains("2 of 2"));
        assert!(i.navigate(&Key::Esc, &log, now));
        assert!(i.find.is_none());
        assert_eq!(i.text, "a draft");
        assert!(!i.navigate(&Key::Esc, &log, now));
    }
}
