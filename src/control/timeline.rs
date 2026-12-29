//! A displayed turn can predate file checkpoints, and editing model context can remove a user message.
//! Align the journal, the remaining transcript and the recorded turn boundaries before cutting either.
use crate::{
    control, export,
    runtime::agent::Agent,
    session, snapshots,
    util::{self, s},
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn first(user: &Value) -> &str {
    s(user, "text").trim().lines().next().unwrap_or_default()
}

#[derive(Debug, PartialEq)]
pub(crate) struct Timeline {
    pub shown: Vec<Value>,
    records: Vec<Value>,
}
impl Timeline {
    /// Once the checkpoint of the last turn is saved, for whatever looks at files.
    pub fn settled(dir: &Path) -> Self {
        snapshots::settle(&dir.join("snapshots.json"));
        Self::read(dir)
    }

    pub fn read(dir: &Path) -> Self {
        let shown =
            export::active_messages(dir).into_iter().filter(|e| e["type"] == "user" && e["queued"] != true).collect();
        Self { shown, records: snapshots::entries(&dir.join("messages.json")) }
    }
    fn at(&self, n: usize) -> Option<usize> {
        (n + self.records.len()).checked_sub(self.shown.len())
    }
    fn record(&self, n: usize) -> Option<&Value> {
        self.at(n).and_then(|i| self.records.get(i))
    }
    pub fn commit(&self, n: usize) -> Option<&str> {
        self.record(n).and_then(|v| v["commit"].as_str()).filter(|s| !s.is_empty())
    }
    pub fn cut(&self, items: &[Value], n: usize) -> Option<usize> {
        let user = self.shown.get(n)?;
        let nth = self.shown[..n].iter().filter(|v| first(v) == first(user)).count();
        export::cut_point(items, self.record(n), s(user, "text"), nth)
    }

    /// Where `cut` is in what a refused edit would bring back, if one waits. Ask before anything is restored.
    pub fn accepted_cut(&self, agent: &Agent, n: usize) -> Result<Option<usize>, String> {
        let Some(items) = agent.accepted_items() else { return Ok(None) };
        let user = self.shown.get(n).ok_or(export::EDIT_WAITS)?;
        let nth = self.shown[..n].iter().filter(|v| first(v) == first(user)).count();
        export::accepted_cut(&items, self.record(n), s(user, "text"), nth).map(Some).ok_or(export::EDIT_WAITS.into())
    }

    pub fn branch(&self, dir: &Path, items: &[Value], n: usize) -> Result<PathBuf, String> {
        if n >= self.shown.len() {
            return Err("There is no such reply to branch from.".into());
        }
        let next = (n + 1 < self.shown.len()).then_some(n + 1);
        let cut = match next {
            None => items.len(),
            Some(i) => self.cut(items, i).ok_or(
                "A context edit took the next message out of the transcript, so the conversation \
                 cannot be cut after this reply.",
            )?,
        };
        let kept = &self.records[..self.at(n + 1).unwrap_or(0)];
        session::fork_at(dir, items[..cut].to_vec(), Some(kept), next)
    }

    /// A `cut` of None leaves the conversation intact. The model is then told on the next turn which files went back.
    pub fn rewind(
        &self,
        agent: &mut Agent,
        n: usize,
        cut: Option<usize>,
        changes: &snapshots::Changes,
    ) -> std::io::Result<()> {
        if let Some(cut) = cut {
            let accepted = self.accepted_cut(agent, n).map_err(std::io::Error::other)?;
            agent.rewind_to(cut, accepted)?;
            // What failed is taken back with the rest: there is nothing to try again.
            agent.meta.insert("status".into(), json!("idle"));
            agent.meta.insert("finish_summary".into(), Value::Null);
            agent.journal("rewind", json!({"users":n}));
            agent.save_meta();
            agent.context_est = None;
            // A checkpoint may just have filled in an earlier message's commit: keep it.
            let _guard = snapshots::records();
            let messages = agent.h.join("messages.json");
            let mut kept = snapshots::entries(&messages);
            kept.truncate(self.at(n).unwrap_or(0));
            util::write_json(&messages, &Value::Array(kept))?;
        } else if !changes.is_empty() {
            let (label, names) = (util::clip(first(&self.shown[n]), 80), control::listing(changes));
            agent.notes.push(format!(
                "[harness] the user put the files back as they were before their message “{label}”: {names}."
            ));
        }
        Ok(())
    }
}
