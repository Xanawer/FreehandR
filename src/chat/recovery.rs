//! A desktop preview is bound to the visible diff. Confirming it uses the prepared restore plan and
//! rechecks the session lock, checkpoint list and on-disk contents without recalculating the user's choice.
use super::*;
use crate::control::timeline::Timeline;
use crate::snapshots::{self, Restore};
use crate::util::s;

#[derive(Debug)]
pub struct UndoReview {
    folder: Snapshots,
    plan: Restore,
    label: String,
    pub files: Vec<Value>,
    pub single: bool,
}

impl UndoReview {
    pub fn prepare(dir: &Path, work: &Path, checkpoint: &str, shown: &str, file: Option<&str>) -> Result<Self, String> {
        if util::FileLock::held(&dir.join(".state/session.lock")) || session::working_in(work, Some(dir)) {
            return Err("A session is working in this folder.".into());
        }
        let folder = Snapshots::new(dir, work);
        let entry = folder
            .last()
            .filter(|e| e["commit"] == checkpoint)
            .ok_or("The latest checkpoint changed. Review the new changes first.")?;
        let result = match file {
            Some(name) => folder.preview_paths(checkpoint, &[name.into()]),
            None => folder.preview_restore_to(checkpoint, true),
        };
        let plan = result.map_err(|e| e.to_string())?;
        if !plan.matches_diff(&folder, shown).map_err(|e| e.to_string())? || folder.last().as_ref() != Some(&entry) {
            return Err("Files changed since the diff was shown. Refresh it to review them again.".into());
        }
        let conflicts = plan.conflicts();
        if !conflicts.is_empty() {
            return Err(snapshots::Error::Conflict(conflicts).to_string());
        }
        let files = plan.files().map_err(|e| e.to_string())?;
        if files.is_empty() {
            return Err("There are no changes from this turn to undo.".into());
        }
        Ok(Self { folder, plan, files, label: s(&entry, "label").into(), single: file.is_some() })
    }
}

fn can_restore(dir: &Path, work: &Path, folder: &Snapshots) -> Result<(), String> {
    if folder.index != dir.join("snapshots.json")
        || !dir.is_dir()
        || work.canonicalize().as_ref().ok() != Some(&folder.workdir)
    {
        return Err("The conversation or working folder changed. Review the changes again.".into());
    }
    if session::working_in(work, Some(dir)) {
        return Err("Another session is working in this folder.".into());
    }
    let cfg = util::read_json(&dir.join("config.json")).map_err(|e| e.to_string())?;
    if let Some(on_disk) = cfg["workdir"].as_str().filter(|s| !s.is_empty()) {
        if Path::new(on_disk).canonicalize().as_ref().ok() != Some(&folder.workdir) {
            return Err("The working folder changed. Review the changes again.".into());
        }
    }
    Ok(())
}

impl Chat {
    pub(crate) fn workdir(&self) -> &Path {
        self.cfg.get("workdir").and_then(Value::as_str).filter(|s| !s.is_empty()).map(Path::new).unwrap_or(&self.cwd)
    }

    pub fn accept_undo(&mut self, review: UndoReview) -> Result<usize, String> {
        let _lock = self.lock_displayed()?;
        let work = self.workdir().to_owned();
        let agent = self.agent.as_mut().unwrap();
        can_restore(&agent.h, &work, &review.folder)?;
        let done = review.folder.apply(review.plan, false).map_err(|e| e.to_string())?;
        if !done.is_empty() {
            agent.notes.push(crate::control::undo_note(&review.label, &done));
            self.question = None;
            crate::background::suggestion::invalidate(&agent.h, None);
        }
        Ok(done.len())
    }

    fn lock_displayed(&mut self) -> Result<util::FileLock, String> {
        let agent = self.agent.as_ref().ok_or("Wait for this turn to finish.")?;
        if !agent.h.is_dir() {
            return Err(CHANGED.into());
        }
        let lock = agent.session_lock().map_err(|e| e.to_string())?;
        if self.refresh() {
            return Err("The conversation changed in another window. Choose a message again.".into());
        }
        let agent = self.agent.as_mut().unwrap();
        agent.load_transcript_if_edited("between turns");
        Ok(lock)
    }

    pub fn branch(&mut self, turn: usize) -> Result<PathBuf, String> {
        let _lock = self.lock_displayed()?;
        let agent = self.agent.as_ref().unwrap();
        Timeline::read(&agent.h).branch(&agent.h, &agent.items, turn)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rewind {
    Conversation,
    Files,
    Both,
}

#[derive(Debug)]
pub struct RewindRequest {
    dir: PathBuf,
    work: PathBuf,
    sha: String,
    n: usize,
}

#[derive(Debug)]
pub struct RewindReview {
    request: RewindRequest,
    timeline: Timeline,
    folder: Snapshots,
    plan: Option<Restore>,
    cut: Option<usize>,
    pub files: Vec<Value>,
    pub file_error: Option<String>,
    pub missing_images: usize,
    draft: Draft,
}

impl RewindReview {
    pub fn text(&self) -> &str {
        &self.draft.text
    }

    pub fn can_restore(&self, scope: Rewind) -> bool {
        (scope == Rewind::Files || self.cut.is_some())
            && (scope == Rewind::Conversation || self.plan.is_some() && !self.files.is_empty())
    }
}

/// Look up the session's copy without following symlinks stored in place of an image or its directory.
fn saved_image(dir: &Path, name: &str) -> Option<Attachment> {
    use rustix::fs::{open, openat, Mode, OFlags};
    use std::io::Read;
    if Path::new(name).file_name()?.to_str()? != name {
        return None;
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let images = open(dir.join("images"), flags | OFlags::DIRECTORY, Mode::empty()).ok()?;
    let file = std::fs::File::from(openat(&images, name, flags, Mode::empty()).ok()?);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut data = vec![];
    file.take(IMAGE_LIMIT as u64 + 1).read_to_end(&mut data).ok()?;
    Attachment::image(name, data).ok()
}

const CHANGED: &str = "The conversation changed. Review the message again.";

impl RewindRequest {
    pub fn prepare(self) -> Result<RewindReview, String> {
        let dir = &self.dir;
        if !dir.is_dir() {
            return Err(CHANGED.into());
        }
        let _lock = util::FileLock::try_exclusive(&dir.join(".state/session.lock"))
            .map_err(|e| e.to_string())?
            .ok_or("Another window is using this conversation.")?;
        let raw = std::fs::read(dir.join("transcript.json")).map_err(|e| e.to_string())?;
        if self.sha != util::sha_hex(&raw) {
            return Err(CHANGED.into());
        }
        let data: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        let items = data.get("items").unwrap_or(&data).as_array().ok_or(CHANGED)?;
        let t = Timeline::read(dir);
        let user = t.shown.get(self.n).ok_or("There is no such message to go back to.")?;
        let cut = t.cut(items, self.n);
        let mut draft = Draft::plain(s(user, "text"));
        for name in user["pictures"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if let Some(file) = saved_image(dir, name) {
                let _ = draft.attach(file);
            }
        }
        let count = user["images"].as_u64().unwrap_or_default() as usize;
        let missing_images = count.saturating_sub(draft.files.len());
        let folder = Snapshots::new(dir, &self.work);
        let mut files = Vec::new();
        let mut preview = || -> Result<Restore, String> {
            if let Some(reason) = folder.disabled() {
                return Err(reason);
            }
            let id = t.commit(self.n).ok_or("No saved file checkpoint for this message.")?;
            can_restore(dir, &self.work, &folder)?;
            let plan = folder.preview_restore_to(id, true).map_err(|e| e.to_string())?;
            files = plan.files().map_err(|e| e.to_string())?;
            let conflicts = plan.conflicts();
            if !conflicts.is_empty() {
                return Err(snapshots::Error::Conflict(conflicts).to_string());
            }
            Ok(plan)
        };
        let (plan, file_error) = match preview() {
            Ok(plan) => (Some(plan), None),
            Err(e) => (None, Some(e)),
        };
        Ok(RewindReview { request: self, timeline: t, folder, plan, cut, files, file_error, draft, missing_images })
    }
}

impl Chat {
    pub fn rewind_request(&self, n: usize) -> Result<RewindRequest, String> {
        let agent = self.agent.as_ref().ok_or("Wait for this turn to finish.")?;
        Ok(RewindRequest {
            dir: agent.h.clone(),
            work: self.workdir().to_owned(),
            sha: agent.transcript_sha.clone(),
            n,
        })
    }

    pub fn accept_rewind(&mut self, mut review: RewindReview, scope: Rewind) -> Result<usize, String> {
        if !review.can_restore(scope) {
            return Err("That rewind is unavailable. Review the message again.".into());
        }
        let req = &review.request;
        if self.dir.as_ref() != Some(&req.dir) {
            return Err(CHANGED.into());
        }
        let _lock = self.lock_displayed()?;
        let work = self.workdir().to_owned();
        let agent = self.agent.as_mut().unwrap();
        let t = &review.timeline;
        if req.sha != agent.transcript_sha || *t != Timeline::read(&agent.h) || req.work != work {
            return Err(CHANGED.into());
        }
        let talk = scope != Rewind::Files;
        let code = scope != Rewind::Conversation;
        let changes = if code {
            can_restore(&agent.h, &work, &review.folder)?;
            review.folder.apply(review.plan.take().ok_or(CHANGED)?, false).map_err(|e| e.to_string())?
        } else {
            t.commit(req.n).and_then(|id| review.folder.changes_since(id).ok()).unwrap_or_default()
        };
        self.question = None;
        let cut = review.cut.filter(|_| talk);
        crate::background::suggestion::invalidate(&agent.h, None);
        t.rewind(agent, req.n, cut, code, &changes).map_err(|e| e.to_string())?;
        if talk {
            self.titling.cancel();
            self.named = None;
            self.fresh = agent.items.is_empty();
            self.conv = Conversation::load(&agent.h);
            self.status = if self.fresh { String::new() } else { render::status_text(agent) };
            self.context = ContextUse::of_agent(agent);
            self.give_back(review.draft);
        }
        Ok(if code { changes.len() } else { 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn only_regular_images_saved_inside_the_session_can_return_to_a_draft() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        fs::create_dir(d.join("images")).unwrap();
        fs::write(d.join("other.gif"), b"GIF89aelsewhere").unwrap();
        fs::write(d.join("images/0001.gif"), b"GIF89astored").unwrap();
        symlink(d.join("other.gif"), d.join("images/0002.gif")).unwrap();
        assert!(matches!(saved_image(d, "0001.gif"), Some(Attachment::Image { .. })));
        assert!(saved_image(d, "0002.gif").is_none());
        assert!(saved_image(d, "../other.gif").is_none());
        assert!(saved_image(d, "missing.png").is_none());
        fs::rename(d.join("images"), d.join("others")).unwrap();
        symlink(d.join("others"), d.join("images")).unwrap();
        assert!(saved_image(d, "0001.gif").is_none());
    }
}
