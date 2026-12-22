//! Keep the terminal in step with a session that another Freehand (a browser, the app, a second terminal) goes on
//! with. What is on screen is tracked apart from `Agent::sync`: several commands sync the agent and draw nothing, so
//! that a change was already taken up says nothing about whether the person has seen it.
use super::Repl;
use crate::background::suggestion::journal_size;
use crate::export;
use crate::render::replayed;
use crate::util::{sha_hex, FileLock};
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};

/// How often an idle terminal looks for a turn from another window: one `stat` of the journal.
pub(super) const FOLLOW: Duration = Duration::from_secs(1);

/// How much of the session is on screen.
#[derive(Default)]
pub(super) struct Seen {
    size: u64,
    count: usize,
    /// The last entry shown. A rewind elsewhere, then new turns, can come back to the same count.
    last: String,
    /// Drawn while another window's turn ran, so its last entries may since have changed.
    partial: bool,
    checked: Option<Instant>,
}

fn identity(entry: Option<&Value>) -> String {
    entry.map(|e| sha_hex(e.to_string().as_bytes())).unwrap_or_default()
}

impl Seen {
    pub(super) fn of(size: u64, entries: &[Value]) -> Self {
        Self { size, count: entries.len(), last: identity(entries.last()), partial: false, checked: None }
    }

    /// Everything saved so far, after this terminal has shown its own part of it.
    pub(super) fn all(dir: &Path) -> Self {
        let size = journal_size(dir);
        Self::of(size, &replayed(export::timeline(dir)))
    }

    /// Something was missed: draw it all again at the next look.
    pub(super) fn stale() -> Self {
        Self { partial: true, ..Self::default() }
    }

    pub(super) fn is_current(&self, dir: &Path) -> bool {
        journal_size(dir) == self.size
    }

    /// Whether *entries* only add to what is on screen.
    fn begins(&self, entries: &[Value]) -> bool {
        !self.partial
            && entries.len() >= self.count
            && identity(self.count.checked_sub(1).map(|i| &entries[i])) == self.last
    }
}

impl Repl {
    fn running_elsewhere(&self) -> bool {
        FileLock::held(&self.dir.join(".state/session.lock"))
    }

    /// Between keys. The lock is only probed once the journal has grown: a probe can get in the way of another
    /// window that is about to start a turn.
    pub(super) fn follow(&mut self) {
        if self.seen.checked.is_some_and(|at| at.elapsed() < FOLLOW / 2) {
            return;
        }
        self.seen.checked = Some(Instant::now());
        self.catch_up_unless_running();
    }

    /// Show what another window did, but not a turn it still runs: that one is shown when it ends.
    pub(super) fn catch_up_unless_running(&mut self) {
        if !self.seen.is_current(&self.dir) && !self.running_elsewhere() {
            self.catch_up();
        }
    }

    /// Take up and show what another window did since. For a caller that holds the session lock, or knows it is free.
    pub(super) fn catch_up(&mut self) {
        if self.agent.sync() {
            self.fresh = self.agent.items.is_empty();
        }
        let size = journal_size(&self.dir);
        // No journal: the session is new, or was moved to the trash. Neither is a reason to clear the screen.
        if size == 0 || size == self.seen.size {
            return;
        }
        let entries = replayed(export::timeline(&self.dir));
        if journal_size(&self.dir) != size {
            return; // a turn has begun meanwhile: look again later
        }
        if self.seen.begins(&entries) {
            let new = &entries[self.seen.count..];
            if !new.is_empty() {
                let mut r = self.renderer.lock().unwrap();
                r.notice("Continued in another window", "dim");
                r.replay_entries(&self.dir, new);
            }
        } else {
            // On a pipe what was printed stays: say so, and go on from here.
            if self.log.is_some() {
                self.draw_conversation(false, false, true);
            }
            self.report("Changed in another window: this is the conversation now.", "dim");
        }
        self.seen = Seen { checked: self.seen.checked, ..Seen::of(size, &entries) };
    }

    /// This terminal has shown all there is: what it just saved itself is not another window's.
    pub(super) fn all_shown(&mut self) {
        self.seen = Seen::all(&self.dir);
    }

    /// After a full draw of *entries*.
    pub(super) fn drawn(&mut self, size: u64, entries: &[Value]) {
        self.seen = Seen { partial: self.running_elsewhere(), ..Seen::of(size, entries) };
    }
}
