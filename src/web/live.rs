//! One controller per open session. Only the worker owns the agent during a turn. The state lock covers
//! its queue, display and replay sequence, and is always released before model calls or network writes.
mod ask;
mod context;
#[cfg(feature = "gui")]
pub(crate) use context::saved_context;
mod queue;
mod recovery;
mod settings;
mod suggestions;
use super::{sidebar, Error, Result};
use crate::background::suggestion::{journal_size, turn_id};
use crate::control::{
    history::{reply_written, Index},
    Session,
};
use crate::questions::Questions;
use crate::runtime::agent::Shared;
use crate::{
    models, pyjson,
    render::{self, ContextUse},
    session,
    snapshots::Snapshots,
    util::{self, s, FileLock, Obj},
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, IoSlice, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Condvar, Mutex,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub(super) struct Conversation {
    pub dir: PathBuf,
    pub cwd: PathBuf,
    pub snaps: Snapshots,
    shared: Arc<Shared>,
    inner: Mutex<Inner>,
    worker: Mutex<Option<JoinHandle<()>>>,
    changed: Condvar,
    watchers: AtomicUsize,
    closed: AtomicBool,
    questions: Arc<Questions<ask::Host>>,
    index: Mutex<Index>,
    /// Files put back one at a time: the version replaced, the checkpoint shown and the paths. Several notices can
    /// be visible at once, so none may use the forced rewind's place.
    reverts: Mutex<Vec<(String, String, Vec<String>)>>,
}

struct Inner {
    session: Option<Session>,
    journal_size: u64,
    elsewhere: bool,
    cfg: Obj,
    meta: Obj,
    /// How full the context is; unlike *meta*, it follows a running turn.
    context: ContextUse,
    items: usize,
    since: f64,
    first: String,
    stopping: bool,
    retry: Value,
    transport: Value,
    doing: Value,
    shell: Option<Arc<AtomicBool>>,
    queue: Vec<queue::FollowUp>,
    /// The worker can use a different level for one queued turn. The composer keeps the chat's level.
    turn_effort: Option<Value>,
    /// Restoring a borrowed model's previous effort must not set the default for unrelated chats.
    restoring_effort: bool,
    pending: Obj,
    suggestion: Value,
    prediction: Option<Arc<Shared>>,
    seq: u64,
    events: VecDeque<Arc<String>>,
    events_bytes: usize,
    asked: Option<usize>,
    last_follow: Instant,
    last_used: Instant,
    /// The reply being streamed, its turn, and where the journal ended before that model call.
    said: String,
    said_turn: Value,
    reply_start: u64,
    /// Unsent messages that could not be saved to `RETURNS`, where the others are.
    returns: Obj,
    /// The open windows, each with the draft checks to send it. These are for one window only and mean nothing later,
    /// so they are not events.
    windows: BTreeMap<u64, Vec<String>>,
}

const EVENT_RING_CAP: usize = 8192;
const EVENT_RING_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Unsent messages, each event until a draft with it is saved: a tab, or the service, can end before that. Several
/// services can have one conversation open, so the file is what counts and none keeps a copy.
const RETURNS: &str = ".state/returns.json";

fn saved_returns(dir: &Path) -> io::Result<Obj> {
    match util::read_json(&dir.join(RETURNS)) {
        Ok(Value::Object(saved)) => Ok(saved),
        Ok(_) => Err(io::Error::other("unreadable returned messages")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Obj::new()),
        Err(e) => Err(e),
    }
}

/// Make one change to the saved ones as they are now.
fn change_returns(dir: &Path, change: impl FnOnce(&mut Obj)) -> io::Result<()> {
    let _lock = FileLock::exclusive(&dir.join(".state/returns.lock"))?;
    let mut saved = saved_returns(dir)?;
    change(&mut saved);
    if saved.is_empty() {
        match std::fs::remove_file(dir.join(RETURNS)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    } else {
        util::write_json(&dir.join(RETURNS), &Value::Object(saved)).map(|_| ())
    }
}

/// A draft has this returned event now: all of it, or only some of its messages, by their IDs.
fn take_return(returns: &mut Obj, return_id: &str, messages: Option<&[String]>) {
    let Some(back) = returns.get_mut(return_id) else { return };
    let left = messages.is_some_and(|ids| {
        for id in ids {
            take_message(back, id);
        }
        back["texts"].as_array().is_some_and(|texts| !texts.is_empty())
    });
    if !left {
        returns.shift_remove(return_id);
    }
}

/// Take one message out of a returned event, with its text and its images.
fn take_message(back: &mut Value, id: &str) {
    let Some(messages) = back["messages"].as_array_mut() else { return };
    let Some(at) = messages.iter().position(|m| m["id"] == id) else { return };
    let count = |m: &Value| m["images"].as_u64().unwrap_or(0) as usize;
    let first = messages[..at].iter().map(count).sum::<usize>();
    let own = count(&messages.remove(at));
    if let Some(texts) = back["texts"].as_array_mut().filter(|texts| at < texts.len()) {
        texts.remove(at);
    }
    if let Some(images) = back["images"].as_array_mut().filter(|images| first + own <= images.len()) {
        images.drain(first..first + own);
    }
}

fn format_sse_frame(seq: u64, event: &Value) -> Arc<String> {
    let mut frame = String::with_capacity(128);
    use std::fmt::Write as _;
    let _ = write!(frame, "id: {seq}\ndata: ");
    pyjson::push_to(&mut frame, event, pyjson::UNICODE);
    frame.push_str("\n\n");
    Arc::new(frame)
}

fn write_frames(mut out: &TcpStream, frames: &[Arc<String>]) -> io::Result<()> {
    if frames.len() == 1 {
        return out.write_all(frames[0].as_bytes());
    }
    const BATCH: usize = 32;
    let mut i = 0;
    while i < frames.len() {
        let end = (i + BATCH).min(frames.len());
        let chunk = &frames[i..end];
        let mut slices = [IoSlice::new(&[]); BATCH];
        for (dst, src) in slices.iter_mut().zip(chunk.iter()) {
            *dst = IoSlice::new(src.as_bytes());
        }
        let mut slice_idx = 0;
        let mut slice_off = 0;
        while slice_idx < chunk.len() {
            slices[slice_idx] = IoSlice::new(&chunk[slice_idx].as_bytes()[slice_off..]);
            match out.write_vectored(&slices[slice_idx..chunk.len()]) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "SSE write zero")),
                Ok(mut n) => {
                    while n > 0 && slice_idx < chunk.len() {
                        let rem = chunk[slice_idx].len() - slice_off;
                        if n >= rem {
                            n -= rem;
                            slice_idx += 1;
                            slice_off = 0;
                        } else {
                            slice_off += n;
                            n = 0;
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        i = end;
    }
    Ok(())
}

impl Inner {
    fn refresh(&mut self, session: &Session) {
        self.cfg.clone_from(&session.agent.cfg);
        self.meta.clone_from(&session.agent.meta);
        self.context = ContextUse::of_agent(&session.agent);
        self.items = session.agent.items.len();
        self.journal_size = journal_size(&session.agent.h);
        self.elsewhere = false;
    }
    fn remember(&mut self, e: Value) {
        self.remember_bounded(e, EVENT_RING_MAX_BYTES);
    }
    fn remember_bounded(&mut self, mut e: Value, max_bytes: usize) {
        match s(&e, "type") {
            "retry" => self.retry = e.clone(),
            "model_call" | "text" | "reasoning" | "tool_start" | "retry_end" | "turn_end" | "transport_fallback"
                if !self.retry.is_null() =>
            {
                self.retry = Value::Null;
            }
            _ => {}
        }
        match s(&e, "type") {
            "transport_fallback" => self.transport = e.clone(),
            "model_call" | "turn_end" if !self.transport.is_null() => {
                self.transport = Value::Null;
            }
            _ => {}
        }
        match s(&e, "type") {
            "text" => self.said += s(&e, "delta"),
            "turn_end" => self.said.clear(),
            _ => {}
        }
        update_doing(&mut self.doing, &e);
        self.seq += 1;
        e["seq"] = json!(self.seq);
        let frame = format_sse_frame(self.seq, &e);
        let frame_len = frame.len();
        if frame_len > max_bytes {
            // Skip caching oversized frames in the ring so memory stays bounded; readers resync from snapshot.
            self.events.clear();
            self.events_bytes = 0;
            return;
        }
        while !self.events.is_empty()
            && (self.events.len() >= EVENT_RING_CAP || self.events_bytes + frame_len > max_bytes)
        {
            if let Some(evicted) = self.events.pop_front() {
                self.events_bytes = self.events_bytes.saturating_sub(evicted.len());
            }
        }
        self.events_bytes += frame_len;
        self.events.push_back(frame);
    }
    fn replay_into(&self, after: u64, out: &mut Vec<Arc<String>>) -> bool {
        if after > self.seq || self.seq - after > self.events.len() as u64 {
            return false;
        }
        let skip = self.events.len() - (self.seq - after) as usize;
        out.extend(self.events.iter().skip(skip).cloned());
        true
    }
    fn replay(&self, after: u64) -> Option<Vec<Arc<String>>> {
        let mut out = Vec::new();
        self.replay_into(after, &mut out).then_some(out)
    }
}

fn update_doing(was: &mut Value, e: &Value) {
    match s(e, "type") {
        "text" if was.get("kind").and_then(Value::as_str) == Some("writing") => return,
        "reasoning" | "model_call" | "tool_end" | "retry_end"
            if was.get("kind").and_then(Value::as_str) == Some("thinking") =>
        {
            return;
        }
        "turn_end" | "idle" | "interrupt" => {
            *was = Value::Null;
            return;
        }
        "retry" | "turn_resume" if was["kind"] == "retrying" => return,
        "compaction_start" if was.get("kind").and_then(Value::as_str) == Some("compacting") => return,
        t if !matches!(
            t,
            "model_call"
                | "reasoning"
                | "tool_end"
                | "retry_end"
                | "text"
                | "tool_start"
                | "retry"
                | "turn_resume"
                | "compaction_start"
        ) =>
        {
            return;
        }
        _ => {}
    }
    *was = doing(e, was);
}

pub(super) fn doing(e: &Value, was: &Value) -> Value {
    match s(e, "type") {
        "model_call" if was["kind"] == "retrying" => was.clone(),
        "model_call" | "reasoning" | "tool_end" | "retry_end" => json!({"kind":"thinking"}),
        "text" => json!({"kind":"writing"}),
        "tool_start" => {
            let args = &e["args"];
            let label = util::clip(&s(args, "description").split_whitespace().collect::<Vec<_>>().join(" "), 120);
            let mut result = if e["name"] == "bash" {
                let text = if label.is_empty() {
                    s(args, "command").lines().map(str::trim).find(|s| !s.is_empty()).unwrap_or("")
                } else {
                    &label
                };
                json!({"kind":"command","text":util::clip(text,160)})
            } else {
                json!({"kind":"tool","text":e["name"]})
            };
            if !label.is_empty() {
                result["label"] = json!(label);
            }
            result
        }
        "retry" | "turn_resume" => json!({"kind":"retrying"}),
        "compaction_start" => json!({"kind":"compacting"}),
        "turn_end" | "idle" | "interrupt" => Value::Null,
        _ => was.clone(),
    }
}

/// The largest image a message of this session may carry.
pub(super) fn image_budget(cfg: &Obj) -> usize {
    crate::inputs::image_limit(cfg).clamp(1024, super::files::IMAGE_MAX)
}

pub(super) fn locked(dir: &Path) -> bool {
    FileLock::held(&dir.join(".state/session.lock"))
}

impl Conversation {
    pub fn open(dir: PathBuf, cwd: PathBuf) -> Result<Arc<Self>> {
        let mut session = Session::new(&dir, &cwd).map_err(Error::refused)?;
        let shared = session.agent.shared.clone();
        let snaps = session.snaps.clone();
        let suggestion = turn_id(&dir);
        Ok(Arc::new_cyclic(|weak| {
            let questions = Arc::new(Questions::new(ask::Host(weak.clone())));
            session.agent.set_user_input(questions.clone());
            let inner = Inner {
                cfg: session.agent.cfg.clone(),
                meta: session.agent.meta.clone(),
                context: ContextUse::of_agent(&session.agent),
                items: session.agent.items.len(),
                journal_size: journal_size(&dir),
                elsewhere: locked(&dir),
                session: Some(session),
                since: 0.,
                first: String::new(),
                stopping: false,
                retry: Value::Null,
                transport: Value::Null,
                doing: Value::Null,
                shell: None,
                queue: vec![],
                turn_effort: None,
                restoring_effort: false,
                pending: Obj::new(),
                suggestion,
                prediction: None,
                seq: 0,
                events: VecDeque::new(),
                events_bytes: 0,
                asked: None,
                last_follow: Instant::now() - Duration::from_secs(1),
                last_used: Instant::now(),
                said: String::new(),
                said_turn: Value::Null,
                reply_start: 0,
                returns: Obj::new(),
                windows: BTreeMap::new(),
            };
            Self {
                dir,
                cwd,
                snaps,
                shared,
                inner: Mutex::new(inner),
                worker: Mutex::default(),
                changed: Condvar::new(),
                watchers: 0.into(),
                closed: false.into(),
                questions,
                index: Mutex::default(),
                reverts: Mutex::default(),
            }
        }))
    }
    pub fn config(&self) -> Obj {
        self.inner.lock().unwrap().cfg.clone()
    }
    pub fn trusted(&self) -> bool {
        self.inner.lock().unwrap().cfg.get("project_instructions") != Some(&Value::Bool(false))
    }
    pub fn workdir(&self) -> PathBuf {
        self.inner
            .lock()
            .unwrap()
            .cfg
            .get("workdir")
            .and_then(Value::as_str)
            .map(sidebar::expand)
            .unwrap_or_else(|| self.cwd.clone())
    }
    pub fn busy(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.session.is_none() || inner.shell.is_some()
    }
    pub fn busy_or_elsewhere(&self) -> bool {
        self.busy() || locked(&self.dir)
    }
    pub(super) fn accessed(&self, floor: Option<u64>) {
        let mut v = self.inner.lock().unwrap();
        v.last_used = Instant::now();
        if let Some(seq) = floor {
            v.seq = seq;
        }
    }

    // The hub owns the sole strong reference. Preserve everything that cannot be reconstructed from disk.
    pub(super) fn idle_since(&self) -> Option<(Instant, u64)> {
        let v = self.inner.try_lock().ok()?;
        if v.session.is_none()
            || v.shell.is_some()
            || v.elsewhere
            || self.watched()
            || !v.returns.is_empty()
            || !v.queue.is_empty()
            || !v.pending.is_empty()
            || v.prediction.is_some()
            || !self.questions.snapshot().is_empty()
            || !self.reverts.try_lock().ok()?.is_empty()
            || self.snaps.overwritten().is_some()
            || crate::snapshots::saving(&self.snaps.index)
        {
            return None;
        }
        Some((v.last_used, v.seq))
    }

    pub fn watched(&self) -> bool {
        self.watchers.load(Ordering::Acquire) > 0
    }
    pub fn activity(&self, row: &mut Value) {
        let v = self.inner.lock().unwrap();
        row["question_count"] = json!(self.question_count());
        if v.session.is_none() {
            row["since"] = json!(v.since);
            row["doing"] = v.doing.clone();
        }
    }

    pub fn question_count(&self) -> usize {
        self.questions.snapshot().iter().map(|q| q["questions"].as_array().map_or(0, Vec::len)).sum()
    }

    pub fn starting(&self) -> Option<(f64, String)> {
        let v = self.inner.lock().unwrap();
        v.session.is_none().then(|| (v.since, v.first.clone()))
    }
    fn state_of(&self, v: &Inner) -> Value {
        let snap = StateSnap::from_inner(v);
        self.state_from_snap(&snap)
    }

    fn state_from_snap(&self, v: &StateSnap) -> Value {
        let (cfg, m) = (&v.cfg, &v.meta);
        let info = session::info(&self.dir);
        let title = info.as_ref().map(|i| i.title.as_str()).filter(|s| !s.is_empty()).unwrap_or(&v.first);
        let busy = v.busy;
        let elsewhere = !busy && locked(&self.dir);
        let key = |k: &str| cfg.get(k).and_then(Value::as_str).unwrap_or_default();
        let count = |k: &str| m.get(k).and_then(Value::as_u64).unwrap_or(0);
        let mut account = render::plan_of(cfg, m);
        if (account.starts_with("Not signed in")
            || account.ends_with("no API key")
            || account.ends_with("--api-key-env names one"))
            && session::credentials_problem(cfg).is_none()
        {
            let base = key("api_base");
            account = format!("Using {}", if base.is_empty() { "the configured service" } else { base });
        }
        let account = account
            .replace("/login, or set", "sign in under Settings, or set")
            .replace("no key: freehand login anthropic", "no key: add one under Settings");
        let pending = v.pending.get("model").and_then(Value::as_str);
        let flags = |k| info.as_ref().is_some_and(|i| sidebar::flag(i, k));
        let mut state = json!({"id":self.dir.file_name().unwrap_or_default().to_string_lossy(),"title":title,
            "cwd":self.cwd,"busy":busy,"project":info.as_ref().and_then(session::Info::project),"stopping":v.stopping,
            "resuming":v.resuming,"retry":v.retry,"transport_notice":v.transport,"elsewhere":elsewhere,
            "pinned":flags("pinned"),
            "archived":flags("archived"),"model":cfg.get("model"),"reasoning_effort":cfg.get("reasoning_effort"),
            "turn_effort":v.turn_effort.as_ref().or_else(|| cfg.get("reasoning_effort")),
            "efforts":session::model_efforts(cfg,pending),"compaction":cfg.get("compaction"),
            "progress_updates":cfg.get("progress_updates")==Some(&Value::Bool(true)),
            "request_user_input":cfg.get("request_user_input").is_none_or(|v| v == &Value::Bool(true)),
            "next_question":cfg.get("next_question")==Some(&Value::Bool(true)),"suggestion_turn":v.suggestion,
            "provider":key("provider"),"models_scope":models::scope(cfg),
            "connection":cfg.get("connection_id").and_then(Value::as_str).unwrap_or("current"),
            "service":sidebar::service(cfg,m.get("auth").and_then(Value::as_str).unwrap_or("")),
            "account":account,"model_calls":count("model_calls"),"since":busy.then_some(v.since),
            "steer":self.shared.steerable(cfg),
            "commands":count("bash_calls"),"items":v.items,"undo_off":self.snaps.disabled(),
            "queued":v.queued,"queued_messages":v.messages,"pending":v.pending,
            "questions":self.questions.snapshot(),"image_max_bytes":image_budget(cfg)});
        if let (Some(state), Value::Object(used)) = (state.as_object_mut(), v.context.json()) {
            state.extend(used);
        }
        if elsewhere {
            state["since"] = json!(info.map(|i| i.asked))
        }
        state
    }
    /// Watch only while a tab is reading. A shared cursor prevents duplicate broadcasts to multiple
    /// tabs. Avoid probing the session lock on every tick, which can prevent another writer starting.
    fn follow(&self, v: &mut Inner, force: bool) {
        if v.session.is_none() || self.closed.load(Ordering::Acquire) {
            return;
        }
        if !force && v.last_follow.elapsed() < Duration::from_millis(400) {
            return;
        }
        v.last_follow = Instant::now();
        let size = journal_size(&self.dir);
        if size == v.journal_size && !v.elsewhere {
            return;
        }
        let was = v.elsewhere;
        let now = locked(&self.dir);
        if size == v.journal_size && was == now {
            return;
        }
        self.invalidate_suggestion(v, false);
        v.asked = None;
        if !now {
            let mut session = v.session.take().unwrap();
            session.agent.sync();
            v.suggestion = turn_id(&self.dir);
            v.refresh(&session);
            v.session = Some(session);
        } else if let Ok(Value::Object(meta)) = util::read_json(&self.dir.join(".state/meta.json")) {
            v.context = ContextUse::of(&v.cfg, &meta);
        }
        v.journal_size = size;
        v.elsewhere = now;
        let history = crate::control::history(&self.dir);
        let state = self.state_of(v);
        self.emit(v, json!({"type":"external","history":history,"state":state,"done":was && !now}));
    }

    /// The conversation as a page opens it, with its state, the reply being written and the number of the last event
    /// in them. None when it kept changing meanwhile.
    pub fn opening(&self, recent: bool) -> Result<Option<Value>> {
        self.follow(&mut self.inner.lock().unwrap(), true);
        // A reply can move from the live text to the journal while a page is being read. Retry that handoff, not
        // every piece of text, and never hold the stream's lock during disk I/O.
        for _ in 0..3 {
            let size = journal_size(&self.dir);
            let page = match recent {
                true => self.index.lock().unwrap().page(&self.dir, None, false)?,
                false => Some(json!({"history":crate::control::history(&self.dir)})),
            };
            let Some(mut page) = page else { return Ok(None) };
            let (start, snap) = {
                // The state belongs to this event number: an older one would miss what happened in between.
                let v = self.inner.lock().unwrap();
                page["said"] = json!(v.said);
                page["said_turn"] = v.said_turn.clone();
                page["seq"] = json!(v.seq);
                let saved = saved_returns(&self.dir).unwrap_or_default();
                page["returned"] = saved.values().chain(v.returns.values()).cloned().collect();
                (v.reply_start, StateSnap::from_inner(&v))
            };
            if page["said"] != "" && reply_written(&self.dir, start, size)? {
                page["said"] = json!("");
            }
            if size == journal_size(&self.dir) {
                page["state"] = self.state_from_snap(&snap);
                return Ok(Some(page));
            }
        }
        Ok(None)
    }

    pub fn earlier(&self, before: &str, sent: bool) -> Result<Option<Value>> {
        Ok(self.index.lock().unwrap().page(&self.dir, Some(before), sent)?)
    }

    /// See `take_return`.
    pub fn received(&self, return_id: &str, messages: Option<&[String]>) -> Result<()> {
        take_return(&mut self.inner.lock().unwrap().returns, return_id, messages);
        Ok(change_returns(&self.dir, |saved| take_return(saved, return_id, messages))?)
    }

    pub fn state(&self) -> Value {
        let snap = {
            let mut v = self.inner.lock().unwrap();
            self.follow(&mut v, true);
            StateSnap::from_inner(&v)
        };
        self.state_from_snap(&snap)
    }
    fn emit(&self, v: &mut Inner, mut event: Value) {
        if event["type"] == "returned" {
            let id = uuid::Uuid::new_v4().simple().to_string();
            event["return_id"] = json!(id);
            let back = event.clone();
            if change_returns(&self.dir, |saved| drop(saved.insert(id.clone(), back))).is_err() {
                v.returns.insert(id, event.clone());
            }
        }
        v.remember(event);
        self.changed.notify_all();
    }
    pub fn signal(&self, event: Value) {
        self.emit(&mut self.inner.lock().unwrap(), event)
    }
    pub fn interrupt(&self) {
        let mut v = self.inner.lock().unwrap();
        if let Some(shell) = &v.shell {
            shell.store(true, Ordering::Release);
            return;
        }
        if v.session.is_none() && !v.stopping {
            v.stopping = true;
            self.emit(&mut v, json!({"type":"stopping"}));
            self.shared.cancel();
        }
    }
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        {
            let mut v = self.inner.lock().unwrap();
            self.cancel_prediction(&mut v);
            if let Some(session) = &v.session {
                session.titling.cancel();
            }
        }
        self.interrupt();
        self.shared.cancel();
        self.changed.notify_all();
    }
    pub fn join(&self) {
        if let Some(worker) = self.worker.lock().unwrap().take() {
            let _ = worker.join();
        }
    }

    pub fn events(
        &self,
        mut out: &TcpStream,
        after: Option<u64>,
        closing: &AtomicBool,
        interval: Duration,
    ) -> io::Result<()> {
        let window = self.window();
        let mut heartbeat = Instant::now();
        let (snap, missed, mut seq) = {
            let mut v = self.inner.lock().unwrap();
            self.follow(&mut v, true);
            let missed = after.and_then(|n| v.replay(n));
            (StateSnap::from_inner(&v), missed, v.seq)
        };
        let mut hello =
            json!({"type":"hello","state":self.state_from_snap(&snap),"resumed":missed.is_some(),"seq":seq});
        if after.is_some() && missed.is_none() {
            // The gap is too long to replay. A page of the conversation takes its place, with what follows after it.
            if let Ok(Some(mut page)) = self.opening(true) {
                seq = page["seq"].as_u64().unwrap_or(seq);
                hello["seq"] = json!(seq);
                hello["state"] = page["state"].take();
                hello["snapshot"] = page;
            }
        }
        let mut pending = Vec::with_capacity(1 + missed.as_ref().map_or(0, Vec::len));
        pending.push(format_sse_frame(seq, &hello));
        if let Some(m) = missed {
            pending.extend(m);
        }
        out.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n\
            Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        )?;
        while !closing.load(Ordering::Acquire) && !self.closed.load(Ordering::Acquire) {
            if pending.is_empty() && heartbeat.elapsed() >= interval {
                out.write_all(b": ping\n\n")?;
                heartbeat = Instant::now();
            }
            if !pending.is_empty() {
                write_frames(out, &pending)?;
            }
            out.flush()?;
            let v = self.inner.lock().unwrap();
            let (mut v, timed) = self
                .changed
                .wait_timeout_while(v, Duration::from_millis(500), |v| {
                    let asked = v.windows.get(&window.id).is_some_and(|checks| !checks.is_empty());
                    seq == v.seq && !asked && !self.closed.load(Ordering::Acquire)
                })
                .unwrap();
            if timed.timed_out() {
                self.follow(&mut v, false);
            }
            pending.clear();
            // Reconnect from a fresh snapshot if the reader has fallen behind the entire ring buffer.
            if !v.replay_into(seq, &mut pending) {
                break;
            }
            seq = v.seq;
            for check in v.windows.get_mut(&window.id).map(std::mem::take).unwrap_or_default() {
                let ask = pyjson::to_string(&json!({"type":"question_drafts","check":check}), pyjson::UNICODE);
                pending.push(Arc::new(format!("data: {ask}\n\n")));
            }
        }
        Ok(())
    }
}

struct StateSnap {
    busy: bool,
    resuming: bool,
    cfg: Obj,
    meta: Obj,
    context: ContextUse,
    items: usize,
    since: f64,
    first: String,
    stopping: bool,
    retry: Value,
    transport: Value,
    pending: Obj,
    turn_effort: Option<Value>,
    suggestion: Value,
    messages: Vec<Value>,
    queued: Vec<String>,
}

impl StateSnap {
    fn from_inner(v: &Inner) -> Self {
        Self {
            busy: v.session.is_none(),
            resuming: v.doing["kind"] == "retrying",
            cfg: v.cfg.clone(),
            meta: v.meta.clone(),
            context: v.context.clone(),
            items: v.items,
            since: v.since,
            first: v.first.clone(),
            stopping: v.stopping,
            retry: v.retry.clone(),
            transport: v.transport.clone(),
            pending: v.pending.clone(),
            turn_effort: v.turn_effort.clone(),
            suggestion: v.suggestion.clone(),
            messages: v.queue.iter().map(|q| q.entry.clone()).collect(),
            queued: v.queue.iter().map(|q| q.text.clone()).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_labels_expire_and_a_manual_retry_lasts_through_dispatch() {
        let mut state = Value::Null;
        let tool = json!({"type":"tool_start","name":"bash","args":{"description":"check the result"}});
        update_doing(&mut state, &tool);
        assert_eq!(state["label"], "check the result");
        for (kind, expected) in [
            ("tool_end", "thinking"),
            ("turn_resume", "retrying"),
            ("model_call", "retrying"),
            ("retry_end", "thinking"),
            ("text", "writing"),
            ("reasoning", "thinking"),
        ] {
            update_doing(&mut state, &json!({"type":kind}));
            assert_eq!(state, json!({"kind":expected}), "{kind}");
        }
    }

    fn empty_inner() -> Inner {
        Inner {
            session: None,
            journal_size: 0,
            elsewhere: false,
            cfg: Obj::new(),
            meta: Obj::new(),
            context: ContextUse::default(),
            items: 0,
            since: 0.0,
            first: String::new(),
            stopping: false,
            retry: Value::Null,
            transport: Value::Null,
            doing: Value::Null,
            shell: None,
            queue: Vec::new(),
            turn_effort: None,
            restoring_effort: false,
            pending: Obj::new(),
            suggestion: Value::Null,
            prediction: None,
            seq: 0,
            events: VecDeque::new(),
            events_bytes: 0,
            asked: None,
            last_follow: Instant::now(),
            last_used: Instant::now(),
            said: String::new(),
            said_turn: Value::Null,
            reply_start: 0,
            returns: Obj::new(),
            windows: BTreeMap::new(),
        }
    }

    #[test]
    fn remember_skips_oversized_frame_and_forces_snapshot_resync() {
        let mut inner = empty_inner();
        let cap = 180;
        inner.remember_bounded(json!({"type": "text", "text": "one"}), cap);
        inner.remember_bounded(json!({"type": "text", "text": "two"}), cap);
        assert_eq!(inner.seq, 2);
        assert_eq!(inner.events.len(), 2);
        assert!(inner.events_bytes <= cap);

        // A single frame larger than the byte budget must never be retained, and must force resync.
        inner.remember_bounded(json!({"type": "history", "text": "x".repeat(cap)}), cap);
        assert_eq!(inner.seq, 3);
        assert!(inner.events.is_empty());
        assert_eq!(inner.events_bytes, 0);

        let mut out = Vec::new();
        assert!(!inner.replay_into(2, &mut out));
        assert!(inner.replay_into(3, &mut out));
        assert!(out.is_empty());

        // Subsequent small frames resume normal replay from the post-resync sequence only.
        inner.remember_bounded(json!({"type": "text", "text": "after"}), cap);
        assert_eq!(inner.seq, 4);
        assert_eq!(inner.events.len(), 1);
        assert!(inner.events_bytes <= cap);
        assert!(!inner.replay_into(2, &mut out));
        assert!(inner.replay_into(3, &mut out));
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn remember_evicts_oldest_events_to_stay_within_byte_budget() {
        let mut inner = empty_inner();
        let cap = 120;
        for i in 0..5 {
            inner.remember_bounded(json!({"type": "text", "text": format!("msg-{i:04}")}), cap);
            let actual: usize = inner.events.iter().map(|f| f.len()).sum();
            assert_eq!(inner.events_bytes, actual);
            assert!(inner.events_bytes <= cap);
        }
        assert_eq!(inner.seq, 5);
        assert!(inner.events.len() < 5);
        let mut out = Vec::new();
        assert!(!inner.replay_into(0, &mut out));
        assert!(inner.replay_into(5 - inner.events.len() as u64, &mut out));
        assert_eq!(out.len(), inner.events.len());
    }
}
