use super::*;
use crate::{
    control::{self, Images},
    inputs,
    runtime::{agent::TurnError, images::image_part},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{thread, time::Instant};

pub(super) struct FollowUp {
    pub entry: Value,
    pub text: String,
    images: Images,
}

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
    pub fn send(self: &Arc<Self>, text: &str, images: Images, mode: &str, native: bool) -> Result<(&'static str, u64)> {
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
        let before = v.seq;
        if v.pending.contains_key("connection_model") {
            return Err(Error::refused("Wait for the connection switch before sending your next message."));
        }
        let Some(session) = v.session.as_mut() else {
            let mut stored = vec![];
            for (name, raw) in &images {
                let path = inputs::store_image(&self.dir.join(".state/queue"), raw)?;
                stored.push(json!({"name":name,"picture":path.file_name().unwrap().to_string_lossy()}));
            }
            let entry = json!({"id":uuid::Uuid::new_v4().simple().to_string(),"text":text,"mode":mode,"images":stored});
            if mode == "steer" {
                self.shared.queue_message(&text, parts(&images));
            }
            v.queue.push(FollowUp { entry, text, images });
            let state = self.state_of(&v);
            self.emit(&mut v, json!({"type":"queue_changed","state":state}));
            return Ok(("queued", before));
        };
        if locked(&self.dir) {
            return Err(Error::refused(
                "The model is working on this session in another \
            Freehand window or terminal. Your message stays in the input: send it once that turn is done.",
            ));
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
        let session = v.session.take().unwrap();
        session.agent.reset_cancel();
        self.invalidate_suggestion(&mut v, true);
        v.since = util::now();
        v.stopping = false;
        let n = self.asked_count(&mut v);
        if n == 0 {
            v.first = session::clip_title(text.lines().next().unwrap_or(""), 80)
        }
        self.emit(&mut v, json!({"type":"user","text":text,"images":images.len(),"n":n}));
        let c = self.clone();
        *self.worker.lock().unwrap() = Some(thread::spawn(move || c.work(session, text, images)));
        Ok(("started", before))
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
        let state = self.state_of(&v);
        self.emit(&mut v, json!({"type":"unqueued","text":entry.text,"queue_id":entry.entry["id"],"state":state}));
        Ok(state)
    }

    fn work(self: Arc<Self>, mut session: Session, mut text: String, mut images: Images) {
        loop {
            let streamed = Arc::downgrade(&self);
            let begin = Instant::now();
            let mut suggestion = Value::Null;
            let result = session.turn(
                &text,
                images,
                Arc::new(move |e| {
                    if let Some(conversation) = streamed.upgrade() {
                        conversation.receive(e);
                    }
                }),
                |dir, result| suggestion = control::record_outcome(dir, result),
            );
            let elapsed = util::float(util::round(begin.elapsed().as_secs_f64(), 1));
            let mut v = self.inner.lock().unwrap();
            v.refresh(&session);
            if session.agent.submitted {
                if let Some(n) = &mut v.asked {
                    *n += 1;
                }
            }
            let mut event = match result {
                Ok((status, summary)) => json!({"type":"turn_end","status":status,
                    "summary":if status=="replied"{""}else{&summary},"elapsed_s":elapsed}),
                Err(TurnError::Cancelled) => {
                    let last = control::history(&self.dir);
                    let kept = last.iter().rev().nth(1).is_some_and(|e| e["cut"] == true);
                    let mut unsent = v.queue.iter().map(|q| q.text.clone()).collect::<Vec<_>>();
                    if !session.agent.submitted {
                        unsent.insert(0, text.clone());
                    }
                    let imgs = v.queue.iter().flat_map(|q| returned(&q.images)).collect::<Vec<_>>();
                    json!({"type":"turn_end","status":"interrupted","summary":"","give_back":unsent,
                        "not_sent":unsent,"returned_images":imgs,"kept":kept})
                }
                Err(TurnError::SessionBusy(_)) => json!({"type":"turn_end","status":"error","not_sent":[text],
                    "give_back":[text],"summary":"The model is working on this session in another Freehand window \
                    or terminal; your message was not sent."}),
                Err(TurnError::Io(message)) => json!({"type":"turn_end","status":"error","summary":message}),
            };
            let ok = matches!(s(&event, "status"), "replied" | "done");
            v.suggestion = suggestion;
            if ok && !v.stopping {
                if let Some(next) = v.next(&self.shared) {
                    self.emit(&mut v, event);
                    self.invalidate_suggestion(&mut v, true);
                    text = next.text;
                    images = next.images;
                    let pics = parts(&images).into_iter().map(|p| p["image_url"].clone()).collect::<Vec<_>>();
                    let n = self.asked_count(&mut v);
                    self.emit(
                        &mut v,
                        json!({"type":"user","text":text,"images":images.len(),"n":n,
                        "pics":pics,"queue_id":next.entry["id"]}),
                    );
                    continue;
                }
            }
            let interrupted = event["status"] == "interrupted";
            if !interrupted && !v.queue.is_empty() {
                let texts = v.queue.iter().map(|q| &q.text).collect::<Vec<_>>();
                let imgs = v.queue.iter().flat_map(|q| returned(&q.images)).collect::<Vec<_>>();
                let back = json!({"type":"returned","texts":texts,"images":imgs});
                self.emit(&mut v, back);
            }
            self.shared.take_pending();
            v.queue.clear();
            v.stopping = false;
            let problem = self.apply_pending(&mut v, &mut session);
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
