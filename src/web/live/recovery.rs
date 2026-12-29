//! Message and checkpoint indices can differ for old sessions. Align them at the most recent turn.
use super::*;
use crate::{
    control::timeline::Timeline,
    control::{self, listing},
    snapshots::{self, Changes},
};

const NO_MESSAGE: &str = "There is no such message to go back to.";
const BUSY: &str = "This waits until the model is done.";

fn restored(e: snapshots::Error) -> Error {
    Error::refused(format!("The files could not be restored: {e}"))
}

fn files(changes: &Changes) -> Vec<Value> {
    changes.iter().map(|(status, path)| json!({"status":status,"path":path})).collect()
}

impl Conversation {
    fn idle<T>(&self, change: bool, f: impl FnOnce(&mut Session) -> Result<T>) -> Result<T> {
        // A text reply can end before its checkpoint is saved. Wait for it before, not under, the lock.
        snapshots::settle(&self.dir.join("snapshots.json"));
        self.at_rest(change, f)
    }

    fn at_rest<T>(&self, change: bool, f: impl FnOnce(&mut Session) -> Result<T>) -> Result<T> {
        let mut inner = self.inner.lock().unwrap();
        if inner.shell.is_some() || self.closed.load(Ordering::Acquire) {
            return Err(Error::refused(BUSY));
        }
        let session = inner.session.as_mut().ok_or_else(|| Error::refused(BUSY))?;
        let _lock = session.agent.session_lock().map_err(|e| Error::refused(e.to_string()))?;
        session.agent.sync();
        session.agent.load_transcript_if_edited("between turns");
        let result = f(session);
        let session = inner.session.take().unwrap();
        inner.refresh(&session);
        inner.session = Some(session);
        if change && result.is_ok() {
            inner.asked = None;
            self.invalidate_suggestion(&mut inner, true);
        }
        result
    }

    pub fn changes(&self, q: &Value) -> Result<Value> {
        let mut empty = json!({"files":[],"patch":"","label":""});
        for name in ["commit", "to"] {
            let sha = s(q, name);
            if !sha.is_empty()
                && (!(7..=64).contains(&sha.len())
                    || !sha.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)))
            {
                return Err(Error::bad("That is not a checkpoint."));
            }
        }
        if let Some(reason) = self.snaps.disabled() {
            empty["off"] = json!(reason);
            return Ok(empty);
        }
        let last;
        let (commit, label) = if s(q, "commit").is_empty() {
            last = match self.snaps.last() {
                Some(v) => v,
                None => return Ok(empty),
            };
            (s(&last, "commit"), s(&last, "label"))
        } else {
            (s(q, "commit"), "")
        };
        let to = q["to"].as_str().filter(|s| !s.is_empty());
        let mut diff = self.snaps.diff(commit, to, 400_000, &[]).map_err(|e| {
            let mut msg = Error::refused(
                "The saved checkpoint for these changes could not be read, so they cannot be \
                shown here. The Git panel still shows the folder's uncommitted changes.",
            );
            msg.data["detail"] = json!(e.to_string());
            msg
        })?;
        diff["label"] = json!(label);
        Ok(diff)
    }

    /// Unlike undo, put back the selected files entirely, with any edits made after the turn. `commit` and `to` are
    /// the checkpoints the page showed: a changed file is not overwritten without another look.
    pub fn revert(&self, paths: &[String], commit: Option<&str>, to: Option<&str>) -> Result<Value> {
        self.idle(true, |session| {
            if let Some(msg) = self.snaps.disabled() {
                return Err(Error::refused(msg));
            }
            let last = self
                .snaps
                .last()
                .ok_or_else(|| Error::refused("There is no checkpoint to put these files back to."))?;
            let start = s(&last, "commit");
            if commit.is_some_and(|c| c != start) {
                return Err(Error::refused("The checkpoint changed. Review the latest changes and try again."));
            }
            let (before, done) = self.snaps.restore_checked(start, paths, to).map_err(restored)?;
            let label = s(&last, "label");
            if !done.is_empty() {
                let mut reverts = self.reverts.lock().unwrap();
                reverts.push((before.clone(), start.into(), done.iter().map(|(_, p)| p.clone()).collect()));
                if reverts.len() > 16 {
                    reverts.remove(0);
                }
                session.agent.notes.push(control::undo_note(label, &done));
            }
            Ok(json!({"label":label,"files":files(&done),"recovery":(!done.is_empty()).then_some(before)}))
        })
    }

    pub fn undo(&self) -> Result<Value> {
        self.idle(true, |session| {
            if let Some(msg) = self.snaps.disabled() {
                return Err(Error::refused(msg));
            }
            let (entry, done) = self
                .snaps
                .undo(true, false)
                .map_err(restored)?
                .ok_or_else(|| Error::refused("Nothing to undo in this session."))?;
            let label = s(&entry, "label");
            if !done.is_empty() {
                session.agent.notes.push(control::undo_note(label, &done));
            }
            Ok(json!({"label":label,"files":files(&done)}))
        })
    }

    /// Put back what a forced rewind replaced, or with `recovery` what one `revert` did.
    pub fn put_back(&self, recovery: Option<&str>) -> Result<Value> {
        self.idle(true, |session| {
            let mut reverts = self.reverts.lock().unwrap();
            let done = if let Some(id) = recovery {
                let at = reverts.iter().position(|r| r.0 == id);
                let at = at.ok_or_else(|| Error::refused("This file recovery is no longer available."))?;
                let (before, shown, paths) = &reverts[at];
                let (_, done) = self.snaps.restore_checked(before, paths, Some(shown)).map_err(restored)?;
                reverts.remove(at);
                done
            } else {
                let (before, paths) = self
                    .snaps
                    .overwritten()
                    .ok_or_else(|| Error::refused("There are no overwritten changes to put back."))?;
                self.snaps.restore_paths(&before, &paths).map_err(restored)?
            };
            if !done.is_empty() {
                session
                    .agent
                    .notes
                    .push(format!("[harness] the user put back their own changes to these files: {}.", listing(&done)));
            }
            Ok(json!({"files":files(&done)}))
        })
    }

    pub fn preview(&self, n: usize) -> Result<Value> {
        self.idle(false, |_| {
            let t = Timeline::read(&self.dir);
            if n >= t.shown.len() {
                return Err(Error::refused(NO_MESSAGE));
            }
            let Some(commit) = t.commit(n).filter(|_| self.snaps.disabled().is_none()) else {
                let off = self.snaps.disabled().unwrap_or_else(|| "No saved file checkpoint for this message.".into());
                return Ok(json!({"files":[],"off":off}));
            };
            Ok(match self.snaps.preview_restore_to(commit, true).and_then(|plan| plan.files()) {
                Ok(files) => json!({"files":files}),
                Err(e) => json!({"files":[],"off":e.to_string()}),
            })
        })
    }

    pub fn rewind(&self, n: usize, what: &str, force: bool) -> Result<Value> {
        let code = matches!(what, "both" | "code");
        let talk = matches!(what, "both" | "conversation");
        if !code && !talk {
            return Err(Error::refused(NO_MESSAGE));
        }
        if code {
            snapshots::settle(&self.dir.join("snapshots.json"));
        }
        self.at_rest(true, |session| {
            let t = Timeline::read(&self.dir);
            let user = t.shown.get(n).ok_or_else(|| Error::refused(NO_MESSAGE))?;
            let cut = if talk {
                Some(t.cut(&session.agent.items, n).ok_or_else(|| {
                    Error::refused(
                        "A context edit took this message out of the transcript; only the files can go back.",
                    )
                })?)
            } else {
                None
            };
            if talk {
                t.accepted_cut(&session.agent, n).map_err(Error::refused)?;
            }
            let commit =
                t.commit(n).filter(|id| code && self.snaps.disabled().is_none() && self.snaps.has_checkpoint(id));
            let (mut changes, mut overwritten) = (vec![], vec![]);
            if let Some(id) = commit {
                // The plan alone says what goes back, as in the preview: files can be as they were at the start and
                // still differ from what the person made of them while a question waited.
                changes = self.snaps.restore_to(id, true, force).map_err(restored)?;
                if !changes.is_empty() {
                    overwritten = self.snaps.overwritten().map(|(_, paths)| paths).unwrap_or_default();
                }
            }
            if !talk && changes.is_empty() {
                return Err(Error::refused("The files have not changed since this message."));
            }
            t.rewind(&mut session.agent, n, cut, &changes)?;
            if talk {
                self.questions.clear();
            }
            Ok(json!({"text":if talk {s(user,"text")}else{""},"conversation":talk,
                "files":changes.len(),"overwritten":overwritten,
                "pictures":if talk{user["pictures"].clone()}else{json!([])},"history":control::history(&self.dir)}))
        })
    }

    pub fn branch(&self, n: usize) -> Result<Value> {
        self.idle(false, |session| {
            let dir = Timeline::read(&self.dir).branch(&self.dir, &session.agent.items, n).map_err(Error::refused)?;
            Ok(json!({"id":dir.file_name().unwrap().to_string_lossy()}))
        })
    }
}
