//! A live session and the events shared by the editor and browser interfaces. Each submission owns the
//! agent and releases its session lock only after recording both ends of the checkpoint.
mod events;
pub(crate) mod history;
pub(crate) mod timeline;
use crate::runtime::{
    agent::{Agent, Prompt, TurnError},
    images::image_part,
};
use crate::snapshots::{Changes, Checkpoint, Snapshots};
use crate::{hooks, inputs, mcp, session, util};
pub(crate) use events::{clip, history, store_queued, OUTPUT_MAX};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

pub(crate) type Listener = Arc<dyn Fn(Value) + Send + Sync>;
pub(crate) type Images = Vec<(String, Vec<u8>)>;
pub(crate) const IMAGES_MAX: usize = 8;

pub(crate) type Outcome = Result<(String, String), TurnError>;

/// CLI turns and rewinds advance the journal without publishing a workbench outcome. A stale
/// marker must not resurrect its suggestion or report the previous turn's error in the inbox.
pub(crate) fn outcome(dir: &Path) -> Value {
    let path = dir.join(".state/workbench.json");
    let Ok(written) = path.metadata().and_then(|m| m.modified()) else { return Value::Null };
    if dir.join("log/journal.jsonl").metadata().and_then(|m| m.modified()).is_ok_and(|time| time > written) {
        return Value::Null;
    }
    util::read_json(&path).unwrap_or_default()
}

pub(crate) fn record_outcome(dir: &Path, result: &Outcome) -> Value {
    let (status, summary) = match result {
        Ok((status, summary)) => (status.as_str(), if status == "replied" { "" } else { summary.as_str() }),
        Err(TurnError::Cancelled) => ("interrupted", ""),
        Err(TurnError::Io(msg)) => ("error", msg.as_str()),
        Err(TurnError::SessionBusy(_)) => return Value::Null,
    };
    let ok = matches!(status, "replied" | "done");
    let id = if ok { json!(uuid::Uuid::new_v4().simple().to_string()) } else { Value::Null };
    let marker = json!({"outcome":status,"time":util::float(util::now()),
        "turn_id":id,"summary":util::clip(summary,300)});
    let _ = util::write_json(&dir.join(".state/workbench.json"), &marker);
    id
}

pub(crate) fn listing(changes: &Changes) -> String {
    let mut names = changes.iter().take(20).map(|(_, p)| p.as_str()).collect::<Vec<_>>().join(", ");
    if changes.len() > 20 {
        names += &format!(" and {} more", changes.len() - 20);
    }
    names
}

pub(crate) fn undo_note(label: &str, done: &Changes) -> String {
    let names = listing(done);
    format!(
        "[harness] the user undid the file changes made since their message \
        “{label}”; these files are back to their earlier state: {names}."
    )
}

pub(crate) struct Session {
    pub agent: Agent,
    pub cwd: PathBuf,
    pub snaps: Snapshots,
    pub names: Option<Vec<String>>,
    pub refresh: bool,
    pub titling: crate::background::Titling,
    /// Why the last turn's file changes cannot be undone, when its command could not wait for the snapshot.
    pub snapshot_warning: Option<String>,
}

impl Session {
    pub fn new(dir: &Path, cwd: &Path) -> Result<Self, String> {
        let mut agent = Agent::new(dir).map_err(|e| e.to_string())?;
        agent.log_to_stderr = false;
        agent.steerable = true;
        hooks::attach(&mut agent, cwd);
        agent.start()?;
        crate::session::apply_conversation_settings(&mut agent);
        let work = agent.cfg.get("workdir").and_then(Value::as_str).map(Path::new).unwrap_or(cwd);
        let snaps = Snapshots::new(dir, work);
        Ok(Self {
            agent,
            cwd: cwd.into(),
            snaps,
            names: None,
            refresh: false,
            titling: Default::default(),
            snapshot_warning: None,
        })
    }

    fn context(&self) -> String {
        // Another process can rewind all the way to an empty transcript while this session stays open.
        if self.agent.items.is_empty() {
            let project = self.agent.cfg.get("project_instructions") != Some(&Value::Bool(false));
            return match &self.names {
                Some(names) => session::context_with_servers(&self.cwd, 40000, project, names),
                None => session::context_block(&self.cwd, 40000, project),
            };
        }
        if self.refresh {
            let note = match &self.names {
                Some(names) if !names.is_empty() => mcp::note(names, &format!("{} mcp", session::own_command())),
                _ => "No MCP servers.".into(),
            };
            return format!(
                "<context>\nMCP connections have been refreshed for this session. \
                The current server list replaces the earlier list.\n{note}\n</context>\n\n"
            );
        }
        String::new()
    }

    pub fn turn(&mut self, asked: &str, images: Images, emit: Listener, end: impl FnOnce(&Path, &Outcome)) -> Outcome {
        self.agent.sync();
        crate::session::apply_conversation_settings(&mut self.agent);
        let asked = if asked.trim().is_empty() { "(see the image)" } else { asked.trim() };
        let text = self.context() + asked;
        self.run(asked, Prompt::from(&text), images, emit, end)
    }

    /// Send the failed model call of `turn` again. Its message is not sent twice.
    pub fn resume(&mut self, turn: i64, emit: Listener, end: impl FnOnce(&Path, &Outcome)) -> Outcome {
        self.agent.sync();
        crate::session::apply_conversation_settings(&mut self.agent);
        self.run("Try again", Prompt::resume(turn), vec![], emit, end)
    }

    fn run(
        &mut self,
        asked: &str,
        prompt: Prompt,
        images: Images,
        emit: Listener,
        end: impl FnOnce(&Path, &Outcome),
    ) -> Outcome {
        let resuming = prompt.resume.is_some();
        let parts = images.iter().filter_map(|(_, bytes)| image_part(bytes)).collect();
        let begin = Instant::now();
        let mut skipped = None;
        self.agent.observer = Some(events::observer(self.agent.h.clone(), emit.clone()));
        let result = self.agent.submit_recorded(
            prompt,
            parts,
            false,
            Agent::interrupted_with_reply,
            |agent| {
                for (_, bytes) in &images {
                    inputs::store_image(&agent.h, bytes)?;
                }
                Checkpoint::start(agent, self.snaps.clone(), asked, resuming)
            },
            |checkpoint, agent, result| {
                skipped = checkpoint.record(agent, |record| emit(record));
                end(&agent.h, result);
            },
        );
        self.agent.observer = None;
        self.snapshot_warning = skipped;
        if self.agent.submitted {
            self.refresh = false;
        }
        if let Ok((status, reply)) = &result {
            hooks::post_turn(&self.agent.h, &self.cwd, status, util::round(begin.elapsed().as_secs_f64(), 1));
            if matches!(status.as_str(), "replied" | "done") {
                self.titling
                    .start(&self.agent.h, asked, reply, move |title| emit(json!({"type":"title","title":title})));
            }
        }
        result
    }
}
