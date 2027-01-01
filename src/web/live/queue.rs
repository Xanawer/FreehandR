use super::*;
use crate::{
    control::{self, Images},
    inputs, modelmetadata,
    runtime::{agent::TurnError, images::image_part},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{thread, time::Instant};

/// What starts a turn: a message, or a failed model call to send again.
enum Input {
    Message { id: String, text: String, images: Images },
    Resume(i64),
}

/// What became of a message: "started" or "queued", the last event before it, and its ID until it is delivered or
/// returned.
pub struct Sent {
    pub result: &'static str,
    pub after: u64,
    pub id: String,
}

pub(super) struct FollowUp {
    pub entry: Value,
    pub text: String,
    images: Images,
}

impl FollowUp {
    fn parts(self) -> (String, String, Images) {
        (s(&self.entry, "id").into(), self.text, self.images)
    }
}

const ELSEWHERE: &str = "The model is working on this session in another Freehand window or terminal. \
    Your message stays in the input: send it once that turn is done.";

fn parts(images: &Images) -> Vec<Value> {
    images.iter().filter_map(|(_, b)| image_part(b)).collect()
}
fn returned(images: &Images) -> Vec<Value> {
    images
        .iter()
        .map(|(name, raw)| {
            let part = image_part(raw).unwrap_or_default();
            json!({"name":name,"data":STANDARD.encode(raw),"url":part["image_url"]})
        })
        .collect()
}

impl Inner {
    fn connection(&self) -> &str {
        self.cfg.get("connection_id").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("current")
    }

    fn choice(&self, key: &str) -> &Value {
        self.pending.get(key).or_else(|| self.cfg.get(key)).unwrap_or(&Value::Null)
    }

    fn queue_settings(&self, entry: &mut Value) {
        let model = self.choice("model");
        entry["model"] = model.clone();
        entry["connection"] = json!(self.connection());
        let offered = session::model_efforts(&self.cfg, model.as_str());
        if !offered.is_empty() {
            entry["efforts"] = json!(offered);
            entry["reasoning_effort"] = modelmetadata::fit_effort(self.choice("reasoning_effort"), &offered);
        }
    }

    fn delivered(&mut self, text: &str) -> Option<FollowUp> {
        let i = self.queue.iter().position(|q| q.entry["mode"] == "steer" && q.text == text)?;
        Some(self.queue.remove(i))
    }
    fn next(&mut self, shared: &Shared) -> Option<FollowUp> {
        if let Some((text, parts)) = shared.take_one() {
            if let Some(entry) = self.delivered(&text) {
                return Some(entry);
            }
            let images = parts
                .iter()
                .filter_map(|p| {
                    let payload = s(p, "image_url").split_once(',')?.1;
                    Some(("image".into(), STANDARD.decode(payload).ok()?))
                })
                .collect();
            return Some(FollowUp { text, images, entry: Value::Null });
        }
        let pos = self.queue.iter().position(|q| q.entry["mode"] == "queue")?;
        Some(self.queue.remove(pos))
    }
}

impl Conversation {
    fn receive(&self, mut event: Value) {
        let mut v = self.inner.lock().unwrap();
        if event["type"] == "user" && event["queued"] == true {
            if let Some(q) = v.delivered(s(&event, "text")) {
                event["queue_id"] = q.entry["id"].clone();
            }
        }
        let kind = s(&event, "type").to_owned();
        if kind == "model_call" {
            v.said.clear();
            v.said_turn = event["turn"].clone();
            v.reply_start = journal_size(&self.dir);
        }
        let Inner { context, cfg, .. } = &mut *v;
        if kind == "usage" {
            context.observe(cfg, &kind, &event["meta"]);
            event = json!({"type":kind,"usage":context.json()});
        } else {
            context.observe(cfg, &kind, &event);
        }
        if matches!(kind.as_str(), "context_edit" | "compaction") {
            event["state"] = self.state_of(&v);
        }
        self.emit(&mut v, event);
    }

    fn asked_count(&self, v: &mut Inner) -> usize {
        if let Some(n) = v.asked {
            return n;
        }
        let n = crate::export::active_events(&self.dir)
            .iter()
            .filter(|e| e["kind"] == "user" && e["queued"] != true && e["context_only"] != true)
            .count();
        v.asked = Some(n);
        n
    }
    pub fn send(self: &Arc<Self>, text: &str, images: Images, mode: &str, native: bool) -> Result<Sent> {
        let text = text.trim();
        if text.is_empty() && images.is_empty() {
            return Err(Error::refused("The message is empty."));
        }
        let text = if text.is_empty() { "(see the image)" } else { text }.to_string();
        if !matches!(mode, "steer" | "queue") {
            return Err(Error::bad("Message mode must be steer or queue."));
        }
        let mut v = self.inner.lock().unwrap();
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::missing());
        }
        let after = v.seq;
        let id = uuid::Uuid::new_v4().simple().to_string();
        if v.pending.contains_key("connection_model") {
            return Err(Error::refused("Wait for the connection switch before sending your next message."));
        }
        let Some(session) = v.session.as_mut() else {
            let mut stored = vec![];
            for (name, raw) in &images {
                let path = inputs::store_image(&self.dir.join(".state/queue"), raw)?;
                stored.push(json!({"name":name,"picture":path.file_name().unwrap().to_string_lossy()}));
            }
            let mut entry = json!({"id":id,"text":text,"mode":mode,"images":stored});
            if mode == "steer" {
                self.shared.queue_message(&text, parts(&images));
            } else {
                v.queue_settings(&mut entry);
            }
            v.queue.push(FollowUp { entry, text, images });
            let state = self.state_of(&v);
            self.emit(&mut v, json!({"type":"queue_changed","state":state}));
            return Ok(Sent { result: "queued", after, id });
        };
        if locked(&self.dir) {
            return Err(Error::refused(ELSEWHERE));
        }
        if native {
            // A native picker changes the session files between turns, not this cached controller.
            session.agent.load_config();
            let provider = session.agent.cfg.get("provider").and_then(Value::as_str);
            session.agent.provider = crate::runtime::providers::get(provider).map_err(Error::refused)?;
            session.agent.load_prompt();
        }
        if let Some(e) = session::credentials_problem(&session.agent.cfg) {
            return Err(Error::refused(e));
        }
        let session = self.begin(&mut v);
        let n = self.asked_count(&mut v);
        if n == 0 {
            v.first = session::clip_title(text.lines().next().unwrap_or(""), 80)
        }
        self.emit(&mut v, json!({"type":"user","text":text,"images":images.len(),"n":n}));
        let c = self.clone();
        let input = Input::Message { id: id.clone(), text, images };
        *self.worker.lock().unwrap() = Some(thread::spawn(move || c.work(session, input)));
        Ok(Sent { result: "started", after, id })
    }

    fn begin(&self, v: &mut Inner) -> Session {
        let session = v.session.take().unwrap();
        session.agent.reset_cancel();
        self.invalidate_suggestion(v, true);
        v.since = util::now();
        v.stopping = false;
        session
    }

    /// Send the failed model call of `turn` again. A second click must never become a message.
    pub fn resume(self: &Arc<Self>, turn: i64) -> Result<&'static str> {
        let mut v = self.inner.lock().unwrap();
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::missing());
        }
        if v.session.is_some() && locked(&self.dir) {
            return Err(Error::refused(ELSEWHERE));
        }
        let session = v.session.as_mut().ok_or_else(|| Error::refused("This waits until the model is done."))?;
        session.agent.sync();
        if !session.agent.can_resume(turn) {
            return Err(Error::refused("This failed request is no longer current."));
        }
        if let Some(e) = session::credentials_problem(&session.agent.cfg) {
            return Err(Error::refused(e));
        }
        let session = self.begin(&mut v);
        let c = self.clone();
        *self.worker.lock().unwrap() = Some(thread::spawn(move || c.work(session, Input::Resume(turn))));
        Ok("started")
    }

    pub fn set_queue_effort(&self, id: &str, effort: &str) -> Result<()> {
        let mut v = self.inner.lock().unwrap();
        let pos = v
            .queue
            .iter()
            .position(|q| q.entry["id"] == id && q.entry["mode"] == "queue")
            .ok_or_else(|| Error::refused("This message is no longer waiting for a separate turn."))?;
        let model = v.queue[pos].entry["model"].as_str();
        if !session::model_efforts(&v.cfg, model).contains(&effort) {
            return Err(Error::refused("Choose a reasoning effort supported by this model."));
        }
        v.queue[pos].entry["reasoning_effort"] = json!(effort);
        let state = self.state_of(&v);
        self.emit(&mut v, json!({"type":"queue_changed","state":state}));
        Ok(())
    }

    pub fn unqueue(&self, text: &str, id: &str) -> Result<Value> {
        let mut v = self.inner.lock().unwrap();
        let read = || Error::refused("The model has read it already.");
        let i = if id.is_empty() {
            v.queue
                .iter()
                .rposition(|q| q.entry["mode"] == "queue" && q.text == text)
                .or_else(|| v.queue.iter().rposition(|q| q.text == text))
        } else {
            v.queue.iter().position(|q| q.entry["id"] == id)
        }
        .ok_or_else(read)?;
        let found = &v.queue[i];
        if found.entry["mode"] == "steer" {
            if v.queue[i + 1..].iter().any(|q| q.entry["mode"] == "steer" && q.text == found.text) {
                return Err(Error::refused("Take back the newest matching message first."));
            }
            if !self.shared.unqueue(&found.text) {
                return Err(read());
            }
        }
        let entry = v.queue.remove(i);
        self.questions.reopen(&entry.text); // an answer goes back to its question, not to the input
        let state = self.state_of(&v);
        self.emit(&mut v, json!({"type":"unqueued","text":entry.text,"queue_id":entry.entry["id"],"state":state}));
        Ok(state)
    }

    // The picker can change while a reply is running. Use the queued model on its original connection,
    // leaving the chat's latest choice pending until a turn can use it or the queue drains.
    fn prepare_next(&self, v: &mut Inner, session: &mut Session, entry: &Value) -> std::result::Result<(), String> {
        let switching = v.pending.contains_key("connection_model");
        let own = entry["model"].as_str();
        if own.is_some() && entry["connection"] != v.connection() {
            return Err("The queued message's connection has changed.".into());
        }
        if !switching && own.is_none_or(|model| model == v.choice("model")) {
            if let Some(problem) = self.apply_pending(v, session) {
                return Err(problem);
            }
        } else if let Some(model) = own.filter(|model| *model != session.agent.model()) {
            if !switching {
                v.pending.entry("model").or_insert_with(|| json!(session.agent.model()));
                if let Some(level) =
                    v.cfg.get("reasoning_effort").filter(|_| !v.pending.contains_key("reasoning_effort"))
                {
                    v.pending.insert("reasoning_effort".into(), level.clone());
                    v.restoring_effort = true;
                }
            }
            crate::chat::change_model(&mut session.agent, &self.dir, model, false)?;
        }
        v.refresh(session);
        if let Some(effort) = entry.get("reasoning_effort") {
            let offered = session::model_efforts(&v.cfg, None);
            if !offered.is_empty() {
                let level = modelmetadata::fit_effort(effort, &offered);
                v.turn_effort = Some(level.clone());
                session.agent.cfg.insert("reasoning_effort".into(), level);
            }
        }
        Ok(())
    }

    fn work(self: Arc<Self>, mut session: Session, mut input: Input) {
        loop {
            let streamed = Arc::downgrade(&self);
            let begin = Instant::now();
            let mut suggestion = Value::Null;
            let emit = Arc::new(move |e| {
                if let Some(conversation) = streamed.upgrade() {
                    conversation.receive(e);
                }
            });
            let end = |dir: &Path, result: &control::Outcome| suggestion = control::record_outcome(dir, result);
            let (sent, result) = match input {
                Input::Message { id, text, images } => {
                    let result = session.turn(&text, images.clone(), emit, end);
                    (Some((id, text, images)), result)
                }
                Input::Resume(turn) => (None, session.resume(turn, emit, end)),
            };
            let replied = result.as_ref().is_ok_and(|(status, _)| matches!(status.as_str(), "replied" | "done"));
            self.questions.finish_turn(replied);
            let elapsed = util::float(util::round(begin.elapsed().as_secs_f64(), 1));
            let mut v = self.inner.lock().unwrap();
            // A stop or failed call ends the override too. The saved session never receives this turn's level.
            if v.turn_effort.take().is_some() {
                if let Some(level) = v.cfg.get("reasoning_effort") {
                    session.agent.cfg.insert("reasoning_effort".into(), level.clone());
                } else {
                    session.agent.cfg.remove("reasoning_effort");
                }
            }
            v.refresh(&session);
            if session.agent.submitted && sent.is_some() {
                if let Some(n) = &mut v.asked {
                    *n += 1;
                }
            }
            // What the session did not take goes back to the person, a message that never became a turn first.
            let mut unsent: Vec<_> = sent.filter(|_| !session.agent.submitted).into_iter().collect();
            let mut event = match result {
                Ok((status, summary)) => json!({"type":"turn_end","status":status,
                    "summary":if status=="replied"{""}else{&summary},"elapsed_s":elapsed,
                    "turn":session.agent.meta["turn"],"snapshot_warning":session.snapshot_warning}),
                Err(TurnError::Cancelled) => {
                    let last = control::history(&self.dir);
                    let kept = last.iter().rev().nth(1).is_some_and(|e| e["cut"] == true);
                    json!({"type":"turn_end","status":"interrupted","summary":"","kept":kept})
                }
                Err(TurnError::SessionBusy(_)) => json!({"type":"turn_end","status":"error",
                    "summary":"The model is working on this session in another Freehand window or terminal; your \
                    message was not sent."}),
                Err(TurnError::Io(message)) => json!({"type":"turn_end","status":"error","summary":message}),
            };
            let interrupted = event["status"] == "interrupted";
            if interrupted {
                unsent.extend(v.queue.drain(..).map(FollowUp::parts));
            }
            if !unsent.is_empty() {
                event["not_sent"] = unsent.iter().map(|(_, text, _)| text.clone()).collect();
            }
            v.suggestion = suggestion;
            let mut problem = None;
            if let Some(next) = (replied && !v.stopping).then(|| v.next(&self.shared)).flatten() {
                if let Err(error) = self.prepare_next(&mut v, &mut session, &next.entry) {
                    problem = Some(error);
                    unsent.push(next.parts());
                } else {
                    self.emit(&mut v, event);
                    self.invalidate_suggestion(&mut v, true);
                    let state = self.state_of(&v);
                    self.emit(&mut v, json!({"type":"queue_changed","state":state}));
                    let (text, images) = (next.text, next.images);
                    let pics = parts(&images).into_iter().map(|p| p["image_url"].clone()).collect::<Vec<_>>();
                    let n = self.asked_count(&mut v);
                    self.emit(
                        &mut v,
                        json!({"type":"user","text":text,"images":images.len(),"n":n,
                        "pics":pics,"queue_id":next.entry["id"]}),
                    );
                    input = Input::Message { id: s(&next.entry, "id").into(), text, images };
                    continue;
                }
            }
            unsent.extend(v.queue.drain(..).map(FollowUp::parts));
            if !unsent.is_empty() {
                // Kept until a draft with them is saved: the page may have been closed when the turn ended.
                // `messages` says whose they are: each ID, and how many of the images are its own.
                let texts = unsent.iter().map(|(_, text, _)| text).collect::<Vec<_>>();
                let imgs = unsent.iter().flat_map(|(_, _, images)| returned(images)).collect::<Vec<_>>();
                let messages =
                    unsent.iter().map(|(id, _, images)| json!({"id":id,"images":images.len()})).collect::<Vec<_>>();
                let back = json!({"type":"returned","texts":texts,"images":imgs,"messages":messages});
                self.emit(&mut v, back);
            }
            self.shared.take_pending();
            if v.stopping {
                self.questions.clear();
            }
            v.stopping = false;
            let problem = problem.or(self.apply_pending(&mut v, &mut session));
            v.refresh(&session);
            v.session = Some(session);
            let state = self.state_of(&v);
            if interrupted {
                event["state"] = state.clone();
            }
            self.emit(&mut v, event);
            let mut idle = json!({"type":"idle","state":state});
            if let Some(error) = problem {
                idle["problem"] = json!(error);
            }
            self.emit(&mut v, idle);
            break;
        }
    }

    pub fn shell(&self, command: &str, mut share: bool) -> Result<Value> {
        let command = command.trim();
        if command.is_empty() {
            return Err(Error::refused("There is no command."));
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let limit = {
            let mut v = self.inner.lock().unwrap();
            if v.shell.is_some() {
                return Err(Error::refused("A shell command is already running. Stop it before starting another."));
            }
            v.shell = Some(cancel.clone());
            self.emit(&mut v, json!({"type":"shell_start","command":command}));
            v.cfg.get("tool_output_max_chars").and_then(Value::as_u64).unwrap_or(40000) as usize
        };
        let run = || -> io::Result<(i32, String)> {
            let mut shell = inputs::Shell::start(command, &self.cwd, limit)?;
            loop {
                if let Some(out) = shell.poll()? {
                    return Ok(out);
                }
                if cancel.load(Ordering::Acquire) {
                    return Ok((-libc::SIGTERM, shell.tail()));
                }
                thread::sleep(Duration::from_millis(15));
            }
        };
        let result = run();
        let mut v = self.inner.lock().unwrap();
        v.shell = None;
        let (rc, mut output) = result?;
        if rc < 0 {
            output += "\n[stopped]";
        }
        if share {
            let text = format!("I ran this command myself:\n$ {command}\n{}\n[exit {rc}]", output.trim_end());
            if let Some(session) = v.session.as_mut() {
                share = session.agent.add_user_context(&text).is_ok();
                v.items = session.agent.items.len();
            } else {
                self.shared.queue_message(&text, vec![]);
            }
        }
        let event = json!({"type":"shell","command":command,"rc":rc,
            "output":control::clip(output.trim_end_matches('\n')),"shared":share});
        self.emit(&mut v, event.clone());
        Ok(event)
    }
}
