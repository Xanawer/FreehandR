//! Start a checkpoint while the model receives its first request. The tool gate and both ends of the file
//! checkpoint belong to this particular submission, inside the session lock.
use super::{entries, Snapshots};
use crate::runtime::agent::{Agent, TurnError};
use crate::util;
use serde_json::{json, Value};
use std::sync::mpsc;
use std::thread::JoinHandle;

pub struct Checkpoint {
    snapshots: Snapshots,
    ready: JoinHandle<Option<String>>,
}

impl Checkpoint {
    pub fn begin(agent: &mut Agent, snapshots: Snapshots, text: &str) -> Result<Self, TurnError> {
        let (tx, rx) = mpsc::channel();
        let store = snapshots.clone();
        let asked = text.chars().take(4000).collect::<String>();
        let items = agent.items.len();
        let time = util::float(util::now());
        let path = agent.h.join("messages.json");
        let ready = std::thread::Builder::new().name("freehand-snapshot".into()).spawn(move || {
            let label = crate::tui::fit(asked.trim().lines().next().unwrap_or(""), 80);
            let commit = store.checkpoint(&label);
            let mut records = entries(&path);
            records.push(json!({"items":items,"commit":commit,"text":asked,"time":time}));
            let _ = util::write_json(&path, &Value::Array(records));
            let _ = tx.send(());
            commit
        })?;
        agent.tools_gate = Some(rx);
        Ok(Self { snapshots, ready })
    }

    pub fn finish(self, agent: &mut Agent) {
        self.finish_with(agent, |_, _, _| {});
    }

    /// Save the same per-turn changes for a live listener and for a conversation reopened later.
    pub(crate) fn record(self, agent: &mut Agent, emit: impl FnOnce(Value)) {
        agent.tools_gate = None;
        if let Ok(Some(id)) = self.ready.join() {
            match self.snapshots.finish_and_diff(&id, 0, &[]) {
                Ok((end, diff)) => {
                    if let Some(files) = diff["files"].as_array().filter(|a| !a.is_empty()) {
                        let mut record = json!({"files":&files[..files.len().min(200)],"commit":id,"to":end});
                        agent.journal("changes", record.clone());
                        record["type"] = json!("changes");
                        emit(record);
                    }
                }
                Err(e) => {
                    let mut state = self.snapshots.state.lock().unwrap();
                    state.disabled = Some(format!("undo is off until the next checkpoint succeeds: {e}"));
                }
            }
        }
    }

    fn finish_with(self, agent: &mut Agent, report: impl FnOnce(&mut Agent, &str, &str)) {
        agent.tools_gate = None;
        if let Ok(Some(id)) = self.ready.join() {
            match self.snapshots.finish(&id) {
                Ok(end) => report(agent, &id, &end),
                Err(e) => {
                    let mut state = self.snapshots.state.lock().unwrap();
                    state.disabled = Some(format!("undo is off until the next checkpoint succeeds: {e}"));
                }
            }
        }
    }
}
