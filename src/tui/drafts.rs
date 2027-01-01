//! Draft actions that run a question or temporarily leave the alternate screen.
use super::{editor, suspended, Choices, Input, ScreenLog};
use crate::util::which;
use std::collections::HashSet;
use std::io::{self, Write};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

impl Input {
    pub(super) fn remember(&mut self, text: &str, now: Instant) {
        let entry = self.drafts.for_history(text);
        if entry.trim().is_empty() || self.history.last() == Some(&entry) {
            return;
        }
        if let (Some(home), Some(files)) = (&self.history_home, &self.files) {
            if let Err(e) = crate::inputs::append_history(home, files.root(), &entry) {
                self.flash(&format!("Could not save history: {e}"), Duration::from_secs(3), now);
            }
        }
        self.history.push(entry);
    }

    pub(super) fn clear_draft(&mut self, now: Instant) {
        let text = std::mem::take(&mut self.text);
        if !text.is_empty() {
            self.text_rev = self.text_rev.wrapping_add(1);
        }
        self.remember(&text, now);
        self.put("");
        self.flash("Cleared · ↑ brings it back", Duration::from_secs(2), now);
    }

    pub fn history_search(&mut self, log: &ScreenLog) {
        let mut seen = HashSet::new();
        let sent: Vec<_> = self.history.iter().rev().filter(|s| seen.insert(s.as_str())).collect();
        if sent.is_empty() {
            self.flash("Nothing sent yet", Duration::from_millis(1500), Instant::now());
            return;
        }
        let rows = sent
            .iter()
            .map(|s| {
                let mut lines = s.lines();
                let first = lines.next().unwrap_or("").chars().take(200).collect();
                let more = if s.contains('\n') { format!("+{} lines", lines.count()) } else { String::new() };
                (first, more)
            })
            .collect();
        let Some(i) = Choices::new("Search what you sent", rows)
            .subtitle("Type to filter · Enter puts it in the input")
            .pick(log)
        else {
            return;
        };
        let chosen = sent[i].clone();
        if self.text != chosen && !self.text.trim().is_empty() {
            let prior = std::mem::take(&mut self.text);
            self.remember(&prior, Instant::now());
        }
        self.put(&chosen);
    }

    pub fn edit_draft(&mut self) {
        let text = self.drafts.expand(&self.text);
        let raw = std::env::var("VISUAL")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("EDITOR").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| if which("nano").is_some() { "nano".into() } else { "vi".into() });
        match suspended(|| edit_text(&raw, &text)) {
            Ok(Some(new)) => self.put(&new),
            Ok(None) => {}
            Err(e) => self.flash(
                &format!("Could not edit message: {e}. Set $VISUAL or $EDITOR"),
                Duration::from_secs(4),
                Instant::now(),
            ),
        }
    }
}

pub(crate) fn editor_command(raw: &str, text: &str, path: &Path) -> io::Result<Command> {
    let args = shlex::split(raw).ok_or_else(|| io::Error::other("invalid editor command"))?;
    let exe = args.first().map(String::as_str).unwrap_or("vi");
    let binary = which(exe).and_then(|p| p.canonicalize().ok()).unwrap_or_else(|| exe.into());
    let name = binary.file_name().and_then(|s| s.to_str()).unwrap_or("").split('.').next().unwrap_or("");
    let (line, col) = (text.split('\n').count(), text.rsplit('\n').next().unwrap_or("").chars().count() + 1);
    let position = match name {
        "vim" | "nvim" | "gvim" | "mvim" => Some("+normal! G$".to_string()),
        "vi" | "nvi" | "pico" => Some(format!("+{line}")),
        "nano" | "rnano" => Some(format!("+{line},{col}")),
        "emacs" | "emacsclient" | "micro" => Some(format!("+{line}:{col}")),
        _ => None,
    };
    let mut cmd = Command::new(exe);
    cmd.args(args.iter().skip(1)).args(position).arg(path);
    Ok(cmd)
}

fn edit_text(raw: &str, text: &str) -> io::Result<Option<String>> {
    let mut file = tempfile::Builder::new().prefix("freehand-").suffix(".md").tempfile()?;
    file.write_all(text.as_bytes())?;
    let mut command = editor_command(raw, text, file.path())?;
    if !editor(&mut command)?.success() {
        return Ok(None);
    }
    let bytes = std::fs::read(file.path())?;
    let mut result = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
    if result.ends_with('\n') {
        result.pop();
    }
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_keeps_arguments_separate_and_commits_only_a_successful_edit() {
        let cmd = editor_command("new-editor --config 'a b'", "text", Path::new("a file.md")).unwrap();
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["--config", "a b", "a file.md"]);
        let raw = r#"sh -c 'echo changed >> "$1"' sh"#;
        assert_eq!(edit_text(raw, "start\n").unwrap(), Some("start\nchanged".to_owned()));
        assert!(edit_text("false", "old").unwrap().is_none());
    }
}
