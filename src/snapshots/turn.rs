//! Start a checkpoint while the model receives its first request. The tool gate and both ends of the file checkpoint
//! belong to this particular submission, inside the session lock.
//!
//! A first command waits a short time for the snapshot, then runs without one. A reply that ran nothing does not wait
//! for it at all: the worker closes the checkpoint itself, and whoever needs it next calls `settle`.
use super::{entries, Snapshots, SKIPPED, TOOL_WAIT};
use crate::runtime::agent::{Agent, Step, TurnError};
use crate::util::{self, FileLock};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Checkpoints still being saved, by the session's index file. Several objects can open one session.
static SAVING: LazyLock<Mutex<HashMap<PathBuf, JoinHandle<()>>>> = LazyLock::new(Default::default);

/// Held to change a messages.json: a checkpoint can end while the person goes back in the conversation.
static RECORDS: Mutex<()> = Mutex::new(());

pub(crate) fn records() -> std::sync::MutexGuard<'static, ()> {
    RECORDS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn saving(index: &Path) -> bool {
    !SAVING.try_lock().is_ok_and(|jobs| jobs.get(index).is_none_or(JoinHandle::is_finished))
}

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
        let _guard = records();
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
        let _guard = records();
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

/// The stretches of a turn in which a question waited. What the person did to the files meanwhile is not the turn's,
/// whatever it runs before and after.
#[derive(Default)]
struct Pauses {
    /// The files when the question came and when the next command started.
    closed: Vec<(String, String)>,
    /// A question since the last command. Its first commit is None when nothing had run since the last boundary.
    open: Option<Option<String>>,
    /// The commands started up to the last boundary.
    commands: u64,
    failed: bool,
}

impl Pauses {
    fn last(&self, start: &str) -> String {
        self.closed.last().map_or(start, |(_, after)| after).to_string()
    }

    fn step(&mut self, step: Step, commands: u64, store: &Snapshots, turn: &Turn) {
        if self.failed || self.open.is_some() == (step == Step::Asking) {
            return;
        }
        if step == Step::Asking && commands == self.commands {
            self.open = Some(None);
            return;
        }
        // Without a checkpoint there is nothing to keep apart. A command has waited for it already.
        let Some(start) = turn.progress.lock().unwrap().commit.clone().flatten() else { return };
        match store.boundary(&start) {
            Ok(now) if step == Step::Asking => self.open = Some(Some(now)),
            Ok(now) => {
                let before = self.open.take().flatten().unwrap_or_else(|| self.last(&start));
                self.closed.push((before, now));
                self.commands = commands;
            }
            Err(e) => {
                // The person's files could no longer be told from the turn's, so it is not offered for undo. Its
                // checkpoint goes with the end of the turn: a slow snapshot still holds the store now.
                self.failed = true;
                store.state.lock().unwrap().disabled =
                    Some(format!("undo is off until the next checkpoint succeeds: {e}"));
            }
        }
    }
}

pub struct Checkpoint {
    snapshots: Snapshots,
    turn: Arc<Turn>,
    commands: u64,
    pauses: Arc<Mutex<Pauses>>,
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
        let commands = agent.commands_started;
        let pauses = Arc::new(Mutex::new(Pauses { commands, ..Default::default() }));
        let (store, work, seen) = (snapshots.clone(), turn.clone(), pauses.clone());
        agent.boundary = Some(Arc::new(move |step, commands| {
            seen.lock().unwrap().step(step, commands, &store, &work);
        }));
        Ok(Self { snapshots, turn, commands, pauses })
    }

    /// The checkpoint of a turn that ran something. Any other turn is closed here, or by its worker later.
    fn ended(&self, agent: &mut Agent) -> Option<String> {
        agent.tools_gate = None;
        agent.boundary = None;
        let mut progress = self.turn.progress.lock().unwrap();
        // Only a command changes files. What the person did while a question waited is not this turn's.
        let ran = agent.commands_started != self.commands && progress.commit.is_some();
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

    /// The checkpoint, unless what the person did in this turn could not be kept apart.
    fn offered(&self, agent: &mut Agent) -> Option<String> {
        if !self.pauses.lock().unwrap().failed {
            return self.ended(agent);
        }
        // Before anything that waits for the store, also when the person stopped the turn before its first command.
        agent.tools_gate = None;
        agent.boundary = None;
        let id = self.turn.progress.lock().unwrap().commit.clone().flatten();
        if let Some(id) = id {
            self.forget_later(agent, id);
        }
        None
    }

    /// The snapshot that was too slow can still hold the store. The turn ends without waiting for it; whoever needs the
    /// checkpoints next does (see `settle`).
    fn forget_later(&self, agent: &Agent, id: String) {
        let (store, index) = (self.snapshots.clone(), self.snapshots.index.clone());
        let saving = FileLock::try_shared(&agent.state_dir.join("checkpoint.lock"));
        let before = SAVING.lock().unwrap().remove(&index);
        let work = move || {
            if let Some(before) = before {
                let _ = before.join();
            }
            let _ = store.forget(&id);
            drop(saving);
        };
        if let Ok(worker) = std::thread::Builder::new().name("freehand-snapshot-forget".into()).spawn(work) {
            SAVING.lock().unwrap().insert(index, worker);
        }
    }

    /// The turn's pauses, and its end when that is not now: nothing ran after the last question.
    fn paused(&self, start: &str) -> (Vec<(String, String)>, Option<String>) {
        let mut pauses = self.pauses.lock().unwrap();
        let end = pauses.open.take().map(|before| before.unwrap_or_else(|| pauses.last(start)));
        (std::mem::take(&mut pauses.closed), end)
    }

    fn off(&self, e: super::Error) {
        let mut state = self.snapshots.state.lock().unwrap();
        state.disabled = Some(format!("undo is off until the next checkpoint succeeds: {e}"));
    }

    pub fn finish(self, agent: &mut Agent) {
        if let Some(id) = self.offered(agent) {
            let (pauses, end) = self.paused(&id);
            if let Err(e) = self.snapshots.finish_turn(&id, &pauses, end) {
                self.off(e);
            }
        }
    }

    /// Save the same per-turn changes for a live listener and for a conversation reopened later. Returns a warning
    /// when a command went ahead of the snapshot.
    pub(crate) fn record(self, agent: &mut Agent, emit: impl FnOnce(Value)) -> Option<String> {
        if let Some(id) = self.offered(agent) {
            let (pauses, end) = self.paused(&id);
            match self.snapshots.finish_and_diff(&id, &pauses, end) {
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
        let lost = self.pauses.lock().unwrap().failed || self.turn.progress.lock().unwrap().expired;
        lost.then(|| SKIPPED.into())
    }
}
