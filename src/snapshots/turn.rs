//! Start a checkpoint while the model receives its first request. The tool gate and both ends of the file checkpoint
//! belong to this particular submission, inside the session lock.
//!
//! A first command waits a short time for the snapshot, then runs without one. A reply that ran nothing does not wait
//! for it at all: the worker closes the checkpoint itself, and whoever needs it next calls `settle`.
use super::{entries, Snapshots, SKIPPED, TOOL_WAIT};
use crate::runtime::agent::{Agent, TurnError};
use crate::util::{self, FileLock};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Checkpoints still being saved, by the session's index file. Several objects can open one session.
static SAVING: LazyLock<Mutex<HashMap<PathBuf, JoinHandle<()>>>> = LazyLock::new(Default::default);

/// Wait for the checkpoint a finished turn of this session left to its worker.
pub(crate) fn settle(index: &Path) {
    let worker = SAVING.lock().unwrap().remove(index);
    if let Some(worker) = worker {
        let _ = worker.join();
    }
}

/// Before the process ends.
pub(crate) fn settle_all() {
    let workers: Vec<_> = SAVING.lock().unwrap().drain().map(|(_, worker)| worker).collect();
    for worker in workers {
        let _ = worker.join();
    }
}

#[derive(Default)]
struct Progress {
    /// Set once the worker is done; None inside when there is no checkpoint.
    commit: Option<Option<String>>,
    /// The first command went ahead without the snapshot.
    expired: bool,
    /// The checkpoint is in the session's list, so the turn may no longer go on without it.
    listed: bool,
    /// The turn ended first, without running anything. Its message is at this place in messages.json.
    slot: Option<usize>,
}

struct Turn {
    progress: Mutex<Progress>,
    changed: Condvar,
    messages: PathBuf,
    message: Value,
    /// A failed call sent again belongs to the message already recorded.
    resuming: bool,
}

impl Turn {
    fn append(&self, commit: Option<&str>) -> usize {
        let mut records = entries(&self.messages);
        let slot = records.len();
        if !self.resuming {
            let mut message = self.message.clone();
            message["commit"] = json!(commit);
            records.push(message);
            let _ = util::write_json(&self.messages, &Value::Array(records));
        }
        slot
    }

    /// Only fill in the turn's own record: the person may have gone back, or sent another message, meanwhile.
    fn fill(&self, slot: usize, commit: &str) {
        let mut records = entries(&self.messages);
        if !self.resuming && records.get(slot) == Some(&self.message) {
            records[slot]["commit"] = json!(commit);
            let _ = util::write_json(&self.messages, &Value::Array(records));
        }
    }

    fn save(&self, store: &Snapshots, label: &str) {
        let commit = store.checkpoint_if(label, |_, save| {
            let mut progress = self.progress.lock().unwrap();
            if progress.expired {
                return Ok(false);
            }
            save()?;
            progress.listed = true;
            Ok(true)
        });
        let mut progress = self.progress.lock().unwrap();
        let ended = progress.slot;
        if let (Some(slot), Some(id)) = (ended, &commit) {
            self.fill(slot, id);
        } else if ended.is_none() && !progress.expired {
            self.append(commit.as_deref());
        }
        progress.commit = Some(commit.clone());
        self.changed.notify_all();
        drop(progress);
        if let (Some(_), Some(id)) = (ended, commit) {
            let _ = store.finish_unchanged(&id);
        }
    }

    /// The tool gate. Every wait of one turn shares the deadline that its first command started.
    fn ready(&self, store: &Snapshots, deadline: &Mutex<Option<Instant>>, wait: Duration) -> bool {
        let deadline = *deadline.lock().unwrap().get_or_insert_with(|| Instant::now() + TOOL_WAIT);
        let progress = self.progress.lock().unwrap();
        let left = deadline.saturating_duration_since(Instant::now()).min(wait);
        let (mut progress, _) = self.changed.wait_timeout_while(progress, left, |p| p.commit.is_none()).unwrap();
        if progress.commit.is_some() || progress.expired {
            return true;
        }
        if Instant::now() < deadline || progress.listed {
            return false;
        }
        progress.expired = true;
        self.append(None);
        store.state.lock().unwrap().disabled = Some(SKIPPED.into());
        true
    }
}

pub struct Checkpoint {
    snapshots: Snapshots,
    turn: Arc<Turn>,
    tool_calls: Value,
}

impl Checkpoint {
    pub fn begin(agent: &mut Agent, snapshots: Snapshots, text: &str) -> Result<Self, TurnError> {
        Self::start(agent, snapshots, text, false)
    }

    pub(crate) fn start(
        agent: &mut Agent,
        snapshots: Snapshots,
        text: &str,
        resuming: bool,
    ) -> Result<Self, TurnError> {
        // Held until the worker is done, so the session is not moved to the trash under it.
        let saving = FileLock::try_shared(&agent.state_dir.join("checkpoint.lock"))?
            .ok_or_else(|| TurnError::Io("A file checkpoint or deletion is in progress. Try again shortly.".into()))?;
        let asked = text.chars().take(4000).collect::<String>();
        let label = crate::tui::fit(asked.trim().lines().next().unwrap_or(""), 80);
        let turn = Arc::new(Turn {
            progress: Default::default(),
            changed: Condvar::new(),
            messages: agent.h.join("messages.json"),
            message: json!({"items": agent.items.len(), "commit": null, "text": asked,
                "time": util::float(util::now())}),
            resuming,
        });
        let before = SAVING.lock().unwrap().remove(&snapshots.index);
        let (store, work) = (snapshots.clone(), turn.clone());
        let worker = std::thread::Builder::new().name("freehand-snapshot".into()).spawn(move || {
            // Consecutive replies may finish before their checkpoints. Keep the records in message order.
            if let Some(before) = before {
                let _ = before.join();
            }
            work.save(&store, &label);
            drop(saving);
        })?;
        SAVING.lock().unwrap().insert(snapshots.index.clone(), worker);
        let (store, gate, deadline) = (snapshots.clone(), turn.clone(), Mutex::new(None));
        agent.tools_gate = Some(Box::new(move |wait| gate.ready(&store, &deadline, wait)));
        let tool_calls = agent.meta["tool_calls"].clone();
        Ok(Self { snapshots, turn, tool_calls })
    }

    /// The checkpoint of a turn that ran something. Any other turn is closed here, or by its worker later.
    fn ended(&self, agent: &mut Agent) -> Option<String> {
        agent.tools_gate = None;
        let mut progress = self.turn.progress.lock().unwrap();
        // A stopped turn can have asked for a command that never got to run.
        let ran = agent.meta["tool_calls"] != self.tool_calls && progress.commit.is_some();
        match (&progress.commit, ran) {
            (Some(commit), true) => commit.clone(),
            (Some(commit), false) => {
                let commit = commit.clone();
                drop(progress);
                if let Some(id) = commit {
                    let _ = self.snapshots.finish_unchanged(&id);
                }
                None
            }
            (None, _) => {
                if !progress.expired {
                    progress.slot = Some(self.turn.append(None));
                }
                None
            }
        }
    }

    fn off(&self, e: super::Error) {
        let mut state = self.snapshots.state.lock().unwrap();
        state.disabled = Some(format!("undo is off until the next checkpoint succeeds: {e}"));
    }

    pub fn finish(self, agent: &mut Agent) {
        if let Some(Err(e)) = self.ended(agent).map(|id| self.snapshots.finish(&id)) {
            self.off(e);
        }
    }

    /// Save the same per-turn changes for a live listener and for a conversation reopened later. Returns a warning
    /// when a command went ahead of the snapshot.
    pub(crate) fn record(self, agent: &mut Agent, emit: impl FnOnce(Value)) -> Option<String> {
        if let Some(id) = self.ended(agent) {
            match self.snapshots.finish_and_diff(&id, 0, &[]) {
                Ok((end, diff)) => {
                    if let Some(files) = diff["files"].as_array().filter(|a| !a.is_empty()) {
                        let mut record = json!({"files":&files[..files.len().min(200)],"commit":id,"to":end});
                        agent.journal("changes", record.clone());
                        record["type"] = json!("changes");
                        emit(record);
                    }
                }
                Err(e) => self.off(e),
            }
        }
        self.turn.progress.lock().unwrap().expired.then(|| SKIPPED.into())
    }
}
