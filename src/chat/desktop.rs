//! Detached turns use the same local service as the workbench. The journal is authoritative on reopen and
//! completion; only the live tail comes from the event stream. Never retry a POST on a dropped connection.
use super::*;
use crate::{conversation::Entry, util::s, web::DesktopSession};

pub(super) struct Background {
    pub client: DesktopSession,
    events: Receiver<Value>,
    initial: Option<Draft>,
    error: Option<String>,
}

impl Chat {
    /// Subscribe without starting a server or replaying the person's last message.
    pub fn open_desktop(dir: &Path, notify: Notify) -> Result<Self, String> {
        let mut chat = Self::open(dir)?;
        if util::FileLock::held(&dir.join(".state/session.lock")) {
            if let Ok(client) = DesktopSession::connect(dir, false) {
                if client.running() {
                    let events = client.watch(None, notify);
                    chat.agent = None;
                    chat.background = Some(Background { client, events, initial: None, error: None });
                }
            }
        }
        Ok(chat)
    }

    /// A follow-up always goes to the worker that owns this turn, even if the preference changed meanwhile.
    pub fn send_desktop(&mut self, draft: &Draft, notify: Notify, keep_running: bool) -> Result<(), String> {
        if self.rx.is_some() || (!keep_running && self.background.is_none()) {
            return self.send_draft(draft, notify);
        }
        if draft.is_empty() {
            return Ok(());
        }
        let (asked, parts) = draft.parts()?;
        let images = draft.files.iter().filter(|f| matches!(f, Attachment::Image { .. }));
        let images: Vec<_> = images
            .zip(&parts)
            .map(|(file, part)| {
                let data = s(part, "image_url").split_once(',').map(|(_, data)| data);
                json!({"name":file.name(),"data":data})
            })
            .collect();
        self.ensure_session()?;
        let dir = self.dir.as_ref().unwrap();
        let client = match &self.background {
            Some(bg) => bg.client.clone(),
            None => DesktopSession::connect(dir, true)?,
        };
        let body = json!({"native":true,"text":asked,"images":images,"mode":"steer"});
        // Do not clear the draft or show 'Working' until the service has actually taken ownership.
        let reply = client.post("message", body)?;
        if reply["result"] == "queued" {
            self.pending.push_back(draft.clone());
            self.queued.push(draft.label());
            if self.background.is_some() {
                return Ok(());
            }
        }
        let started = reply["result"] == "started";
        if started {
            self.conv.sent(&asked, false);
            if self.title.is_empty() {
                self.title = session::clip_title(asked.lines().next().unwrap_or(""), 80);
            }
        }
        let events = client.watch(reply["after"].as_u64(), notify);
        self.background = Some(Background { client, events, initial: started.then(|| draft.clone()), error: None });
        self.started = Some(util::now());
        self.question = None;
        self.agent = None;
        Ok(())
    }

    /// Follow a turn that something other than a message from here started.
    pub(super) fn watch_service(&mut self, client: DesktopSession, notify: Notify) {
        let events = client.watch(None, notify);
        self.background = Some(Background { client, events, initial: None, error: None });
        self.started = Some(util::now());
        self.question = None;
        self.agent = None;
    }

    pub(super) fn poll_background(&mut self) -> bool {
        let Some(mut bg) = self.background.take() else { return false };
        let mut changed = false;
        let dir = self.dir.as_ref().unwrap();
        loop {
            let event = match bg.events.try_recv() {
                Ok(event) => event,
                Err(TryRecvError::Empty) => {
                    self.background = Some(bg);
                    return changed;
                }
                Err(TryRecvError::Disconnected) => {
                    bg.error = Some("Lost contact with the background service. Check Activity before retrying.".into());
                    break;
                }
            };
            changed = true;
            let kind = s(&event, "type");
            let state = &event["state"];
            if let Some(now) = ContextUse::from_json(state).or_else(|| ContextUse::from_json(&event["usage"])) {
                self.context = now;
            }
            if let Some(asks) = state["questions"].as_array() {
                self.asks.clone_from(asks);
            }
            let now = util::now();
            match kind {
                "question_drafts" => self.report_drafts(&bg.client, s(&event, "check")),
                "returned" => {
                    // Taken once they are all drafts of this window. A page's own message waits for that page.
                    let own: Vec<_> =
                        self.pending.iter().chain(&bg.initial).filter_map(|d| Some(d.parts().ok()?.0)).collect();
                    let texts = event["texts"].as_array().into_iter().flatten().filter_map(Value::as_str);
                    if texts.clone().count() > 0 && texts.clone().all(|t| own.iter().any(|o| o.trim() == t)) {
                        let _ = bg.client.post("received", json!({"id":event["return_id"]}));
                    }
                }
                "hello" | "queue_changed" | "unqueued" => {
                    self.queued = state["queued"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect();
                    if kind == "hello" {
                        self.started = state["since"].as_f64().or(self.started);
                        let next = &state["pending"];
                        if self.next_model.is_none() {
                            let name = next["connection_model"]["model"].as_str().or_else(|| next["model"].as_str());
                            self.next_model = name.map(|name| NextModel::Here(name.into()));
                        }
                        if event["resumed"] != true {
                            if state["busy"] != true {
                                break;
                            }
                            self.conv = Conversation::history(dir, true);
                        }
                    }
                }
                "user" => {
                    let queued = event["queued"] == true || event["queue_id"].is_string();
                    if queued {
                        self.pending.pop_front();
                        if !self.queued.is_empty() {
                            self.queued.remove(0);
                        }
                    }
                    if queued || bg.initial.is_none() {
                        self.conv.sent(s(&event, "text"), event["queued"] == true);
                    }
                }
                "text" | "reasoning" | "block_end" => {
                    let name = match kind {
                        "text" => "response.output_text.delta",
                        "reasoning" => "response.reasoning_summary_text.delta",
                        _ => "response.output_item.done",
                    };
                    self.conv.apply("stream", &json!({"event":name,"data":event}), now);
                }
                "tool_end" if event["name"] == crate::questions::TOOL => self.conv.apply(kind, &event, now),
                "tool_end" => {
                    let result = format!("{}\n[{}]", s(&event, "output"), s(&event, "status"));
                    self.conv.apply(kind, &json!({"result":result}), now);
                }
                "model_call" | "tool_start" | "compaction_start" | "retry" => self.conv.apply(kind, &event, now),
                "title" => self.title = s(&event, "title").into(),
                "turn_end" => {
                    if event["status"] == "error" {
                        bg.error = Some(s(&event, "summary").into());
                    }
                    if let Some(draft) = bg.initial.take() {
                        // After a stop the queued messages are listed too; after an error only this one can be.
                        let unsent = event["not_sent"].as_array().map_or(0, Vec::len);
                        if unsent > if event["status"] == "error" { 0 } else { self.queued.len() } {
                            self.pending.push_front(draft);
                        }
                    }
                }
                "idle" => {
                    if let Some(problem) = event["problem"].as_str() {
                        bg.error = Some(problem.into());
                    }
                    break;
                }
                _ => {}
            }
        }
        self.started = None;
        self.queued.clear();
        self.options.clear();
        // The service applies its pending selection before idle; do not apply it twice on reopen.
        self.next_model = None;
        // Re-read full tool output, attachments, settings, and the final reply, even if the stream was truncated.
        match Self::open(dir) {
            Ok(chat) => {
                self.agent = chat.agent;
                self.shared = chat.shared;
                self.fresh = chat.fresh;
                self.cfg = chat.cfg;
                self.title = chat.title;
                self.status = chat.status;
                self.context = chat.context;
                self.conv = chat.conv;
                self.question = chat.question;
            }
            Err(e) => bg.error = Some(e),
        }
        if let Some(text) = bg.error {
            if !matches!(self.conv.entries.last(), Some(Entry::Note { text: t, .. }) if *t == text) {
                self.conv.entries.push(Entry::Note { text, error: true });
            }
        }
        for draft in std::mem::take(&mut self.pending) {
            self.give_back(draft);
        }
        true
    }
}
